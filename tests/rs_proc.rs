use cuttle::proc;
use std::sync::Mutex;
use std::time::Duration;
use tempfile::TempDir;

// Tests mutate process-wide CUTTLE_RUN_DIR, so serialize them with a mutex.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Bounded poll: spin until `f` is true or the timeout passes (issue #85:
/// no fixed sleep where the effect is observable).
fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn setup_run_dir() -> (std::sync::MutexGuard<'static, ()>, TempDir) {
    let g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    (g, dir)
}

#[test]
fn spawn_is_alive_and_recorded() {
    let (_g, dir) = setup_run_dir();
    let info = proc::spawn("t-sleep", &["sleep".into(), "300".into()], None).unwrap();
    assert!(info.pid > 0);
    assert!(proc::alive("t-sleep"));
    assert!(dir.path().join("run/t-sleep.json").exists());
    assert!(proc::stop("t-sleep", Duration::from_secs(5)));
}

/// Detached children (setsid) survive a killed test binary unless they watch
/// CUTTLE_OWNER_PID. Integration tests set that so a SIGKILL'd `cargo test`
/// cannot leave stub-litellm / temp controller stacks behind.
#[cfg(unix)]
#[test]
fn child_exits_when_cuttle_owner_pid_dies() {
    let (_g, _dir) = setup_run_dir();
    let mut owner = std::process::Command::new("sleep")
        .arg("300")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let owner_pid = owner.id();
    std::env::set_var("CUTTLE_OWNER_PID", owner_pid.to_string());
    let info = proc::spawn("t-owner-watch", &["sleep".into(), "300".into()], None).unwrap();
    std::env::remove_var("CUTTLE_OWNER_PID");
    assert!(proc::running_pid(info.pid), "child must start");

    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(owner_pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    );
    let _ = owner.wait();

    assert!(
        wait_until(Duration::from_secs(5), || !proc::running_pid(info.pid)),
        "child must die once CUTTLE_OWNER_PID exits"
    );
    let _ = proc::stop("t-owner-watch", Duration::from_secs(1));
}

#[cfg(unix)]
#[test]
fn owner_watch_allows_oneshot_touch() {
    let (_g, dir) = setup_run_dir();
    let marker = dir.path().join("touched");
    std::env::set_var("CUTTLE_OWNER_PID", std::process::id().to_string());
    let info = proc::spawn(
        "t-touch",
        &["touch".into(), marker.to_string_lossy().into_owned()],
        None,
    )
    .unwrap();
    std::env::remove_var("CUTTLE_OWNER_PID");
    assert!(
        wait_until(Duration::from_secs(2), || marker.exists()),
        "oneshot touch under owner-watch must still create the file; pid={} log={}",
        info.pid,
        proc::log_tail("t-touch", 500)
    );
}

#[test]
fn stop_terminates_and_cleans() {
    let (_g, dir) = setup_run_dir();
    proc::spawn("t-sleep", &["sleep".into(), "300".into()], None).unwrap();
    assert!(proc::stop("t-sleep", Duration::from_secs(5)));
    assert!(!proc::alive("t-sleep"));
    assert!(!dir.path().join("run/t-sleep.json").exists());
}

#[test]
fn adopt_recovers_pid_after_memory_loss() {
    let (_g, _dir) = setup_run_dir();
    let info = proc::spawn("t-sleep", &["sleep".into(), "300".into()], None).unwrap();
    let again = proc::adopt("t-sleep").unwrap();
    assert_eq!(again.pid, info.pid);
    proc::stop("t-sleep", Duration::from_secs(5));
}

#[test]
fn adopt_returns_none_for_dead_process() {
    let (_g, _dir) = setup_run_dir();
    let info = proc::spawn("t-sleep", &["sleep".into(), "300".into()], None).unwrap();
    #[cfg(unix)]
    {
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(info.pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
    }
    assert!(
        wait_until(Duration::from_secs(2), || proc::adopt("t-sleep").is_none()),
        "killed process must stop being adoptable"
    );
}

/// Legacy records (no start time) are identified by their command line, and
/// that comparison must be exact, not a substring match.
#[test]
fn adopt_rejects_cmdline_mismatch_and_substring() {
    let (_g, dir) = setup_run_dir();
    let info = proc::spawn("t-real", &["sleep".into(), "300".into()], None).unwrap();
    let meta_path = dir.path().join("run/t-real.json");
    let raw = std::fs::read_to_string(&meta_path).unwrap();
    // Simulate a record written before start times were captured.
    let mut val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    val.as_object_mut().unwrap().remove("start_time");
    let legacy = serde_json::to_string(&val).unwrap();

    std::fs::write(
        &meta_path,
        legacy.replace("\"300\"", "\"999\""),
    )
    .unwrap();
    assert!(proc::adopt("t-real").is_none());

    // Substring "30" vs "300" must also reject
    std::fs::write(&meta_path, legacy.replace("\"300\"", "\"30\"")).unwrap();
    assert!(proc::adopt("t-real").is_none());

    // With the untouched record the child is still ours (start time).
    std::fs::write(&meta_path, &raw).unwrap();
    assert!(proc::adopt("t-real").is_some());

    #[cfg(unix)]
    {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(info.pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
}

#[cfg(unix)]
fn spawn_session_leader(argv: &[&str]) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }
    cmd.spawn().unwrap()
}

fn write_meta(dir: &TempDir, name: &str, val: serde_json::Value) {
    let path = dir.path().join("run").join(format!("{name}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_string(&val).unwrap()).unwrap();
}

/// The 2026-12-08 outage: after a reboot the recorded pid was recycled by an
/// unrelated session leader (pgid == pid), so `owned` claimed a stranger as
/// our child and cuttled never started the stack. A matching process group is
/// not identity; the command line is.
#[cfg(unix)]
#[test]
fn owned_rejects_recycled_pid_that_merely_shares_its_group() {
    let (_g, dir) = setup_run_dir();
    let mut stranger = spawn_session_leader(&["sleep", "60"]);
    let pid = stranger.id();
    write_meta(
        &dir,
        "recycled-controller",
        serde_json::json!({
            "pid": pid,
            "argv": ["/usr/local/bin/cuttle", "controller", "--port", "8099"],
            "started_ts": 1_700_000_000.0,
            "pgid": pid,
        }),
    );

    assert!(!proc::owned("recycled-controller"));
    assert!(!proc::alive("recycled-controller"));

    // `down` must never signal a stranger, especially not its whole group.
    proc::stop("recycled-controller", Duration::from_secs(1));
    assert!(proc::running_pid(pid), "a recycled pid must not be killed");

    let _ = stranger.kill();
    let _ = stranger.wait();
}

/// A process started after our recorded child cannot be that child, even if
/// its argv was spoofed to match.
#[test]
fn owned_rejects_mismatched_start_time() {
    let (_g, dir) = setup_run_dir();
    let info = proc::spawn("t-started", &["sleep".into(), "300".into()], None).unwrap();
    let path = dir.path().join("run/t-started.json");
    let mut val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    val["start_time"] = serde_json::json!(1);
    std::fs::write(&path, serde_json::to_string(&val).unwrap()).unwrap();

    assert!(!proc::owned("t-started"));

    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(info.pid as i32),
        nix::sys::signal::Signal::SIGTERM,
    );
}

/// Identity is stable across exec: `bash -c "exec sleep"` keeps the same pid
/// and start time, so it must still count as ours after the rewrite.
#[test]
fn owned_survives_exec_argv_rewrite() {
    let (_g, _dir) = setup_run_dir();
    proc::spawn(
        "t-exec",
        &["bash".into(), "-c".into(), "exec sleep 300".into()],
        None,
    )
    .unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || proc::owned("t-exec")),
        "exec keeps pid and start time"
    );
    assert!(proc::stop("t-exec", Duration::from_secs(5)));
}

/// A stale process-group id must not send the signal to the wrong group, but
/// the identified process itself is still stoppable.
#[cfg(unix)]
#[test]
fn stop_with_stale_pgid_kills_only_the_pid() {
    let (_g, dir) = setup_run_dir();
    let info = proc::spawn("t-stale-pgid", &["sleep".into(), "300".into()], None).unwrap();
    let path = dir.path().join("run/t-stale-pgid.json");
    let mut val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    val["pgid"] = serde_json::json!(info.pid + 1000);
    std::fs::write(&path, serde_json::to_string(&val).unwrap()).unwrap();

    assert!(proc::stop("t-stale-pgid", Duration::from_secs(5)));
    assert!(!proc::running_pid(info.pid));
}

#[test]
fn stop_without_process_is_a_noop() {
    let (_g, _dir) = setup_run_dir();
    assert!(proc::stop("never-spawned", Duration::from_secs(2)));
}

#[test]
fn spawn_records_post_exec_cmdline_and_log() {
    let (_g, dir) = setup_run_dir();
    proc::spawn(
        "t-reexec",
        &["bash".into(), "-c".into(), "exec sleep 300".into()],
        None,
    )
    .unwrap();
    assert!(proc::running("t-reexec"));
    assert!(wait_until(Duration::from_secs(2), || {
        proc::refresh_meta("t-reexec").is_some()
    }));
    assert!(proc::alive("t-reexec"));
    assert!(proc::stop("t-reexec", Duration::from_secs(5)));
    assert!(!proc::running("t-reexec"));

    proc::spawn(
        "t-echo",
        &["bash".into(), "-c".into(), "echo hello-from-child".into()],
        None,
    )
    .unwrap();
    let log_path = dir.path().join("run/t-echo.log");
    assert!(wait_until(Duration::from_secs(2), || {
        std::fs::read_to_string(&log_path)
            .map(|l| l.contains("hello-from-child"))
            .unwrap_or(false)
    }));
}

/// Issue #81: a child log grown past CUTTLE_LOG_CAP_MB is truncated to its
/// tail half at spawn — capped, tail preserved, no log deleted.
#[test]
fn spawn_rotates_child_log_past_cap() {
    let (_g, dir) = setup_run_dir();
    std::env::set_var("CUTTLE_LOG_CAP_MB", "1");
    let run = dir.path().join("run");
    std::fs::create_dir_all(&run).unwrap();
    let log = run.join("t-cap.log");
    let mut grown = vec![b'a'; 1_500_000];
    grown.extend_from_slice(b"TAIL-MARKER\n");
    std::fs::write(&log, grown).unwrap();

    proc::spawn("t-cap", &["sleep".into(), "30".into()], None).unwrap();
    let capped_len = std::fs::metadata(&log).unwrap().len();
    assert!(
        capped_len <= 1_024 * 1_024,
        "log still {capped_len} bytes after spawn"
    );
    assert!(
        std::fs::read_to_string(&log).unwrap().ends_with("TAIL-MARKER\n"),
        "rotation must preserve the tail"
    );
    std::env::remove_var("CUTTLE_LOG_CAP_MB");
    assert!(proc::stop("t-cap", Duration::from_secs(5)));
}

/// Issue #81: the daemon/TUI health poll (owned/running) is the periodic
/// touch — a log that grew past the cap while the child runs gets capped.
#[test]
fn owned_caps_oversized_child_log() {
    let (_g, dir) = setup_run_dir();
    std::env::set_var("CUTTLE_LOG_CAP_MB", "1");
    proc::spawn("t-cap2", &["sleep".into(), "30".into()], None).unwrap();
    let log = dir.path().join("run/t-cap2.log");
    let mut grown = vec![b'b'; 1_500_000];
    grown.extend_from_slice(b"TAIL-MARKER\n");
    std::fs::write(&log, grown).unwrap();

    assert!(proc::owned("t-cap2"));
    let capped_len = std::fs::metadata(&log).unwrap().len();
    assert!(
        capped_len <= 1_024 * 1_024,
        "log still {capped_len} bytes after owned() touch"
    );
    assert!(std::fs::read_to_string(&log).unwrap().ends_with("TAIL-MARKER\n"));
    std::env::remove_var("CUTTLE_LOG_CAP_MB");
    assert!(proc::stop("t-cap2", Duration::from_secs(5)));
}
