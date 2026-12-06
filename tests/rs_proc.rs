use cuttle::proc;
use std::sync::Mutex;
use std::time::Duration;
use tempfile::TempDir;

// Tests mutate process-wide CUTTLE_RUN_DIR, so serialize them with a mutex.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn setup_run_dir() -> (std::sync::MutexGuard<'static, ()>, TempDir) {
    let g = ENV_LOCK.lock().unwrap();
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
    std::thread::sleep(Duration::from_millis(200));
    assert!(proc::adopt("t-sleep").is_none());
}

#[test]
fn adopt_rejects_cmdline_mismatch_and_substring() {
    let (_g, dir) = setup_run_dir();
    let info = proc::spawn("t-real", &["sleep".into(), "300".into()], None).unwrap();
    let meta_path = dir.path().join("run/t-real.json");
    let raw = std::fs::read_to_string(&meta_path).unwrap();
    std::fs::write(&meta_path, raw.replace("\"300\"", "\"999\"")).unwrap();
    assert!(proc::adopt("t-real").is_none());

    // Substring "30" vs "300" must also reject
    std::fs::write(&meta_path, raw.replace("\"300\"", "\"30\"")).unwrap();
    assert!(proc::adopt("t-real").is_none());

    #[cfg(unix)]
    {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(info.pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
}

#[test]
fn stop_refuses_foreign_pgid() {
    let (_g, dir) = setup_run_dir();
    let info = proc::spawn("t-pgid", &["sleep".into(), "300".into()], None).unwrap();
    let meta_path = dir.path().join("run/t-pgid.json");
    let mut val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    val["pgid"] = serde_json::json!(info.pid + 1000);
    std::fs::write(&meta_path, serde_json::to_string(&val).unwrap()).unwrap();

    proc::stop("t-pgid", Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(200));
    assert!(proc::running_pid(info.pid));

    #[cfg(unix)]
    {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(info.pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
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
    std::thread::sleep(Duration::from_millis(300));
    proc::refresh_meta("t-reexec");
    assert!(proc::alive("t-reexec"));
    assert!(proc::stop("t-reexec", Duration::from_secs(5)));
    assert!(!proc::running("t-reexec"));

    proc::spawn(
        "t-echo",
        &["bash".into(), "-c".into(), "echo hello-from-child".into()],
        None,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let log = std::fs::read_to_string(dir.path().join("run/t-echo.log")).unwrap();
    assert!(log.contains("hello-from-child"));
}
