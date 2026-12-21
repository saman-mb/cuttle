use cuttle::daemon::{
    cluster_ports, default_children, ensure_master_key, install_service_with_ctl, load_env_file,
    port_in_use, record_cluster_path, resolve_cluster_path, service_paths,
    uninstall_service_with_ctl, Child, Daemon,
};
use cuttle::proc;
use std::net::TcpListener;
use std::sync::Mutex;
use tempfile::TempDir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn setup_env() -> (std::sync::MutexGuard<'static, ()>, TempDir) {
    let g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    std::env::set_var("HOME", dir.path());
    // If this test binary is SIGKILL'd, detached children die with it instead
    // of leaking stub http.server / litellm processes under /var/folders.
    std::env::set_var("CUTTLE_OWNER_PID", std::process::id().to_string());
    (g, dir)
}

/// Failure diagnostics for a spawned stub child: recorded pid, liveness,
/// and its live command line (`ps` state catches stopped/zombie children
/// that a log tail alone cannot distinguish on CI runners).
fn child_diag(name: &str) -> String {
    let pid = proc::recorded_pid(name);
    let ps = pid
        .map(|p| {
            std::process::Command::new("ps")
                .args(["-o", "stat=,command=", "-p", &p.to_string()])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let port = pid.and_then(|_| {
        // Best-effort: derive from the live argv's trailing port token.
        std::process::Command::new("ps")
            .args(["-o", "command=", "-p", &pid.unwrap().to_string()])
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .split_whitespace()
                    .filter_map(|t| t.parse::<u16>().ok())
                    .next_back()
            })
    });
    let lsof = port
        .map(|p| {
            std::process::Command::new("lsof")
                .args(["-nP", &format!("-iTCP:{p}"), "-sTCP:LISTEN"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    format!(
        "pid={pid:?} running={} ps=[{ps}] lsof=[{lsof}] log:\n{}",
        proc::running(name),
        proc::log_tail(name, 2000)
    )
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn stub_child(name: &str) -> Child {
    let port = free_port();
    stub_child_on(name, port)
}

fn stub_child_on(name: &str, port: u16) -> Child {
    let py = std::env::current_dir()
        .unwrap()
        .join(".venv/bin/python")
        .to_string_lossy()
        .into_owned();
    let bin = if std::path::Path::new(&py).exists() {
        py
    } else {
        "python3".to_string()
    };
    let mut c = Child::new(
        name,
        vec![
            bin,
            "-m".into(),
            "http.server".into(),
            "--bind".into(),
            "127.0.0.1".into(),
            port.to_string(),
        ],
        port,
    );
    c.health_path = "/".into();
    c
}

#[test]
fn start_adopt_status_stop_children() {
    let (_g, _dir) = setup_env();
    let a = stub_child("stub-a");
    let b = stub_child("stub-b");
    let d = Daemon::new("/nonexistent", Some(vec![a.clone(), b.clone()]), "rendered");

    // 60s: python http.server blocks in getfqdn() (reverse DNS in
    // server_bind, before listen) for >15s on macos CI runners.
    let res = d.start_children(60.0);
    assert!(
        res.error.is_none(),
        "{:?}\nstub-a: {}\nstub-b: {}",
        res.error,
        child_diag("stub-a"),
        child_diag("stub-b")
    );
    assert_eq!(res.started, vec!["stub-a", "stub-b"]);
    assert!(proc::alive("stub-a") && proc::alive("stub-b"));

    let pid_before = proc::adopt("stub-a").unwrap().pid;
    let res2 = d.start_children(60.0);
    assert_eq!(res2.adopted, vec!["stub-a", "stub-b"]);
    assert_eq!(proc::adopt("stub-a").unwrap().pid, pid_before);

    let st = d.status();
    assert!(st.children["stub-a"].alive);
    assert!(st.children["stub-a"].healthy);

    let stopped = d.stop_children();
    assert_eq!(stopped.stopped.len(), 2);
    assert!(!proc::alive("stub-a") && !proc::alive("stub-b"));
}

#[test]
fn children_survive_exec_rewrites() {
    let (_g, _dir) = setup_env();
    let port = free_port();
    let mut c = Child::new(
        "stub-shim",
        vec![
            "bash".into(),
            "-c".into(),
            format!("exec python3 -m http.server --bind 127.0.0.1 {port}"),
        ],
        port,
    );
    c.health_path = "/".into();
    let d = Daemon::new("/nonexistent", Some(vec![c]), "rendered");
    let res = d.start_children(60.0);
    assert!(
        res.error.is_none(),
        "{:?}\nstub-shim: {}",
        res.error,
        child_diag("stub-shim")
    );
    assert!(d.status().children["stub-shim"].alive);
    let stopped = d.stop_children();
    assert_eq!(stopped.stopped, vec!["stub-shim"]);
    assert!(!proc::running("stub-shim"));
}

#[test]
fn missing_binary_and_port_collision_return_clear_errors() {
    let (_g, _dir) = setup_env();
    let missing = Child::new(
        "stub-missing",
        vec!["/nonexistent/binary-x".into()],
        free_port(),
    );
    let d = Daemon::new("/nonexistent", Some(vec![missing]), "rendered");
    let res = d.start_children(2.0);
    let err = res.error.unwrap();
    assert!(err.contains("/nonexistent/binary-x"));

    let a = stub_child("stub-col");
    let listener = TcpListener::bind(("127.0.0.1", a.port)).unwrap();
    let d2 = Daemon::new("/nonexistent", Some(vec![a.clone()]), "rendered");
    let res2 = d2.start_children(2.0);
    let err2 = res2.error.unwrap();
    assert!(err2.contains(&a.port.to_string()));
    assert!(!proc::alive("stub-col"));
    drop(listener);
}

#[test]
fn port_in_use_detects_listener() {
    let port = free_port();
    assert!(!port_in_use(port));
    let l = TcpListener::bind(("127.0.0.1", port)).unwrap();
    assert!(port_in_use(port));
    drop(l);
}

#[test]
fn ensure_master_key_generates_and_keeps_existing() {
    let (_g, dir) = setup_env();
    let path = dir.path().join("cluster.yaml");
    std::fs::write(
        &path,
        "version: 2\ngateway:\n  port: 4000\nhosts: {}\nmodels: {}\nrouting: {}\n",
    )
    .unwrap();
    let key = ensure_master_key(&path).unwrap();
    assert!(key.starts_with("sk-cuttle-"));
    assert_eq!(ensure_master_key(&path).unwrap(), key);
    // Issue #22: the generated key lives in ~/.cuttle/master.key (0600),
    // never written into cluster.yaml and no yaml backup snapshot is made.
    let key_file = crate::proc::home_dir().join(".cuttle").join("master.key");
    let text = std::fs::read_to_string(&key_file).unwrap();
    assert_eq!(text.trim(), key);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let yaml_text = std::fs::read_to_string(&path).unwrap();
    assert!(!yaml_text.contains("master_key"), "cluster.yaml must not gain a key");
    assert!(!dir.path().join("backups").exists());
}

#[test]
fn cluster_ports_default_children_and_env_file() {
    let (_g, dir) = setup_env();
    let path = dir.path().join("cluster.yaml");
    std::fs::write(
        &path,
        "version: 2\ngateway:\n  port: 4100\n  controller_port: 8199\n  litellm_port: 4101\n  master_key: sk-x\n",
    )
    .unwrap();
    assert_eq!(cluster_ports(Some(&path)), (4100, 8199, 4101));
    assert_eq!(
        cluster_ports(Some(&dir.path().join("missing.yaml"))),
        (4000, 8099, 4001)
    );
    let children = default_children(&path, dir.path(), 4100, 8199, 4101);
    let litellm = children
        .iter()
        .find(|c| c.name == "cuttle-litellm")
        .unwrap();
    assert_eq!(
        litellm.env.get("LITELLM_MASTER_KEY").map(String::as_str),
        Some("sk-x")
    );
    // `--config` must be absolute: the daemon can be started from any cwd.
    let cfg = litellm
        .argv
        .iter()
        .position(|a| a == "--config")
        .map(|i| litellm.argv[i + 1].clone())
        .unwrap();
    let canonical_cluster_dir = std::fs::canonicalize(dir.path()).unwrap();
    assert!(
        cfg.starts_with(canonical_cluster_dir.to_str().unwrap()),
        "litellm config must resolve under the cluster dir, got {cfg}"
    );

    let env_file = dir.path().join(".env");
    std::fs::write(&env_file, "CLOUD_KEY=abc\n# comment\nEMPTY_LINE_OK=yes\n").unwrap();
    let env = load_env_file(&env_file);
    assert_eq!(env.get("CLOUD_KEY").map(String::as_str), Some("abc"));
    assert_eq!(env.get("EMPTY_LINE_OK").map(String::as_str), Some("yes"));
}

#[test]
fn resolve_cluster_path_prefers_cwd_then_recorded() {
    let (_g, dir) = setup_env();
    let orig_cwd = std::env::current_dir().unwrap();

    let cluster_dir = dir.path().join("cluster");
    std::fs::create_dir_all(&cluster_dir).unwrap();
    let cluster_file = cluster_dir.join("cluster.yaml");
    std::fs::write(&cluster_file, "version: 2\n").unwrap();
    record_cluster_path(&cluster_file).unwrap();

    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::env::set_current_dir(&other).unwrap();
    let resolved = resolve_cluster_path().unwrap();
    // cwd has no cluster.yaml -> recorded cluster used
    assert_eq!(
        std::fs::canonicalize(resolved).unwrap(),
        std::fs::canonicalize(&cluster_file).unwrap()
    );

    // cwd has cluster.yaml -> cwd wins
    std::fs::write(other.join("cluster.yaml"), "version: 2\n").unwrap();
    let resolved2 = resolve_cluster_path().unwrap();
    assert_eq!(
        std::fs::canonicalize(resolved2).unwrap(),
        std::fs::canonicalize(other.join("cluster.yaml")).unwrap()
    );

    std::env::set_current_dir(orig_cwd).unwrap();
}

#[test]
fn service_install_and_uninstall_renders_without_touching_launchctl() {
    let (_g, dir) = setup_env();
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(&cluster, "version: 2\n").unwrap();

    assert_eq!(install_service_with_ctl(&cluster, false).unwrap(), 0);
    let (svc_path, _) = service_paths();
    let text = std::fs::read_to_string(&svc_path).unwrap();
    assert!(text.contains("daemon"));
    assert!(text.contains("run"));
    assert!(!text.contains("~/"));

    assert_eq!(uninstall_service_with_ctl(false).unwrap(), 0);
    assert!(!svc_path.exists());
}

/// The 2026-12-06 outage: children lost their tracking metadata (daemon
/// restart / rewritten run dir), so `down` reported "not running" while the
/// processes still held their ports, and `up`/`apply` errored out instead of
/// recovering. Port + command-line identity must recover them.
#[test]
fn untracked_child_holding_its_port_is_still_stopped_and_restarted() {
    let (_g, dir) = setup_env();
    let child = stub_child("stub-orphan");
    let d = Daemon::new("/nonexistent", Some(vec![child.clone()]), "rendered");

    let res = d.start_children(60.0);
    assert!(
        res.error.is_none(),
        "{:?}\nstub-orphan: {}",
        res.error,
        child_diag("stub-orphan")
    );
    assert!(port_in_use(child.port));

    // Simulate lost metadata: the process lives, the record is gone.
    std::fs::remove_file(dir.path().join("run").join("stub-orphan.json")).unwrap();
    assert!(!proc::owned("stub-orphan"), "precondition: tracking is lost");
    assert!(
        proc::pid_matches_argv(
            proc::pid_listening_on(child.port).expect("port owner"),
            &child.argv
        ),
        "precondition: the port owner is identifiable as ours"
    );

    // down must stop it, not claim it is not running.
    let stop = d.stop_children();
    assert_eq!(stop.stopped, vec!["stub-orphan".to_string()], "{stop:?}");
    assert!(
        stop.not_running.is_empty(),
        "an untracked child holding its port must never be reported as not running: {stop:?}"
    );
    // SIGTERM returns before the kernel releases the listening socket.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && port_in_use(child.port) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!port_in_use(child.port), "the port must be released");

    // up must recover: restart in place without a port collision error.
    let res2 = d.start_children(60.0);
    assert!(res2.error.is_none(), "{:?}", res2.error);
    assert_eq!(res2.started, vec!["stub-orphan".to_string()]);
    assert!(proc::owned("stub-orphan"));
    assert!(port_in_use(child.port));

    let _ = d.stop_children();
}

/// The 2026-12-08 outage: after a reboot the recorded pid was recycled by an
/// unrelated session leader, so `owned` claimed it as our child, the daemon
/// "adopted" a process that was not there, and the whole stack failed to
/// start in a restart loop. A stale record must be replaced, never adopted,
/// and the stranger must be left alone.
#[cfg(unix)]
#[test]
fn start_children_replaces_recycled_pid_instead_of_adopting_a_stranger() {
    use std::os::unix::process::CommandExt;
    let (_g, dir) = setup_env();
    let child = stub_child("stub-recycled");

    // A stranger that leads its own process group, like a launchd/system
    // daemon that inherited the old pid after the reboot.
    let mut bystander = std::process::Command::new("sleep");
    bystander.arg("60");
    unsafe {
        bystander.pre_exec(|| {
            nix::unistd::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }
    let mut bystander = bystander.spawn().unwrap();
    let pid = bystander.id();

    let meta_dir = dir.path().join("run");
    std::fs::create_dir_all(&meta_dir).unwrap();
    std::fs::write(
        meta_dir.join("stub-recycled.json"),
        serde_json::json!({
            "pid": pid,
            "argv": child.argv,
            "started_ts": 1_700_000_000.0,
            "pgid": pid,
        })
        .to_string(),
    )
    .unwrap();

    let d = Daemon::new("/nonexistent", Some(vec![child.clone()]), "rendered");
    let res = d.start_children(60.0);
    assert!(
        res.error.is_none(),
        "{:?}\nstub-recycled: {}",
        res.error,
        child_diag("stub-recycled")
    );
    assert!(res.adopted.is_empty(), "a stranger must never be adopted");
    assert_eq!(res.started, vec!["stub-recycled".to_string()]);
    assert!(port_in_use(child.port));
    assert!(
        proc::running_pid(pid),
        "the unrelated process must never be signalled"
    );

    let _ = d.stop_children();
    let _ = bystander.kill();
    let _ = bystander.wait();
}

#[test]
fn foreign_listener_on_the_port_is_still_refused() {    let (_g, _dir) = setup_env();
    let child = stub_child("stub-foreign");
    // A listener that is NOT our child: a plain socket owned by this test.
    let listener = TcpListener::bind(("127.0.0.1", child.port)).unwrap();
    let d = Daemon::new("/nonexistent", Some(vec![child.clone()]), "rendered");

    let res = d.start_children(2.0);
    let err = res.error.expect("a foreign listener must be refused");
    assert!(err.contains(&child.port.to_string()), "{err}");
    assert!(!proc::owned("stub-foreign"));
    drop(listener);
}

#[test]
fn launchd_plist_marks_launch_context_for_local_network_privacy() {
    // Issue #78: the daemon context must be detectable so LAN probe failures
    // can be diagnosed as macOS Local Network Privacy instead of AP isolation.
    let plist = cuttle::daemon::render_launchd_plist("/tmp/cluster", "/usr/local/bin/cuttle");
    assert!(
        plist.contains("<key>CUTTLE_LAUNCH_CONTEXT</key><string>launchd</string>"),
        "plist must set CUTTLE_LAUNCH_CONTEXT=launchd:\n{plist}"
    );
}

#[test]
fn status_reports_untracked_child_holding_its_port() {
    // Issue #36: a child that died and lost its pidfile must still be visible
    // when something else (a stale copy) is listening on its port.
    let (_g, dir) = setup_env();
    let port = free_port();
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let d = Daemon::new(dir.path().join("cluster.yaml"), Some(vec![stub_child_on("router", port)]), "rendered");
    let st = d.status();
    let child = st.children.get("router").unwrap();
    assert!(!child.alive, "no pidfile means the child is not tracked as alive");
    assert_eq!(
        child.untracked_pid,
        Some(std::process::id()),
        "the process holding the port must be reported as untracked: {child:?}"
    );
}

#[test]
fn status_untracked_pid_is_none_when_port_is_free() {
    let (_g, dir) = setup_env();
    let port = free_port();
    let d = Daemon::new(dir.path().join("cluster.yaml"), Some(vec![stub_child_on("router", port)]), "rendered");
    let st = d.status();
    assert_eq!(st.children.get("router").unwrap().untracked_pid, None);
}

#[test]
fn stale_binary_is_true_when_disk_binary_is_newer_than_process_start() {
    let started = 1_000.0;
    assert!(
        cuttle::daemon::binary_newer_than_ts(Some(started + 10.0), started),
        "mtime 10s after process start must mark the child stale"
    );
}

#[test]
fn stale_binary_is_false_when_disk_binary_is_older_than_process_start() {
    let started = 1_000.0;
    assert!(
        !cuttle::daemon::binary_newer_than_ts(Some(started - 60.0), started),
        "binary built before the process started is not stale"
    );
}

#[test]
fn stale_binary_is_false_when_binary_mtime_is_unknown() {
    let started = 1_000.0;
    assert!(
        !cuttle::daemon::binary_newer_than_ts(None, started),
        "a missing binary must not be reported as stale"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn reconnect_macos_executable_embeds_local_network_purpose() {
    let output = std::process::Command::new("otool")
        .args(["-l", env!("CARGO_BIN_EXE_cuttle")])
        .output().unwrap();
    assert!(output.status.success());
    let metadata = String::from_utf8(output.stdout).unwrap();
    assert!(metadata.contains("sectname __info_plist"));
    assert!(metadata.contains("cmd LC_UUID"));
    let binary = std::fs::read(env!("CARGO_BIN_EXE_cuttle")).unwrap();
    let key = b"<key>NSLocalNetworkUsageDescription</key>";
    assert!(binary.windows(key.len()).any(|s| s == key));
}
