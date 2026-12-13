use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProcInfo {
    pub pid: u32,
    pub argv: Vec<String>,
    pub started_ts: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProcMeta {
    pid: u32,
    argv: Vec<String>,
    started_ts: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pgid: Option<i32>,
    /// Process start time in seconds since the UNIX epoch. Stable across
    /// `exec`, unlike argv, and therefore the primary identity signal for a
    /// tracked child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_time: Option<u64>,
}

pub fn home_dir() -> PathBuf {
    if let Some(h) = std::env::var_os("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

pub fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    if p == "~" {
        return home_dir();
    }
    PathBuf::from(p)
}

pub fn run_dir() -> PathBuf {
    if let Ok(val) = std::env::var("CUTTLE_RUN_DIR") {
        if !val.trim().is_empty() {
            return expand_tilde(val.trim());
        }
    }
    home_dir().join(".cuttle").join("run")
}

fn meta_path(name: &str) -> PathBuf {
    run_dir().join(format!("{name}.json"))
}

fn log_path(name: &str) -> PathBuf {
    run_dir().join(format!("{name}.log"))
}

/// Issue #81: bound a child log by truncating it in place to its tail half
/// when it grows past `log_cap_bytes()` (CUTTLE_LOG_CAP_MB, default 50 MB).
///
/// In-place rather than a rename because the child holds this file open for
/// its whole life: O_APPEND writers keep landing after the retained tail and
/// no file a user might be reading disappears. The head half is dropped, not
/// archived — the simplest honest bound: the log never exceeds the cap and
/// the most recent (most crash-relevant) content survives. Checked at spawn
/// and from the `owned()`/`running()` health polls, so growth stays bounded
/// even while a child runs for weeks; costs one stat() when under the cap.
fn cap_child_log(path: &Path) {
    let cap = crate::router::telemetry::log_cap_bytes();
    let Ok(len) = fs::metadata(path).map(|m| m.len()) else {
        return; // absent: nothing to cap
    };
    if len <= cap {
        return;
    }
    let Ok(mut f) = OpenOptions::new().read(true).open(path) else {
        return;
    };
    // Keep the tail half, snapped forward to the next newline when one is
    // findable in the first 4 KiB so the first retained line stays whole.
    let mut start = len / 2;
    let mut probe = [0u8; 4096];
    if f.seek(SeekFrom::Start(start)).is_ok() {
        if let Ok(n) = f.read(&mut probe) {
            if let Some(nl) = probe[..n].iter().position(|&b| b == b'\n') {
                start += nl as u64 + 1;
            }
        }
    }
    let mut tail: Vec<u8> = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_ok() && f.read_to_end(&mut tail).is_ok() {
        // Rewrite the same inode; concurrent appends may interleave in the
        // brief truncate window — acceptable for a best-effort bound.
        let _ = fs::write(path, &tail);
    }
}

fn read_meta(name: &str) -> Option<ProcMeta> {
    let text = fs::read_to_string(meta_path(name)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn recorded_pid(name: &str) -> Option<u32> {
    read_meta(name).map(|m| m.pid)
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn refresh_pid(pid_u32: u32) -> Option<(System, Pid)> {
    let pid = Pid::from_u32(pid_u32);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    if sys.process(pid).is_some() {
        Some((sys, pid))
    } else {
        None
    }
}

fn is_alive_non_zombie(pid_u32: u32) -> bool {
    #[cfg(unix)]
    {
        // Reap if it happens to be a direct child of this process that already exited
        let _ = nix::sys::wait::waitpid(
            nix::unistd::Pid::from_raw(pid_u32 as i32),
            Some(nix::sys::wait::WaitPidFlag::WNOHANG),
        );
    }
    let Some((sys, pid)) = refresh_pid(pid_u32) else {
        return false;
    };
    let Some(proc_) = sys.process(pid) else {
        return false;
    };
    proc_.status() != ProcessStatus::Zombie
}

fn live_cmdline(pid_u32: u32) -> Option<Vec<String>> {
    #[cfg(unix)]
    {
        let _ = nix::sys::wait::waitpid(
            nix::unistd::Pid::from_raw(pid_u32 as i32),
            Some(nix::sys::wait::WaitPidFlag::WNOHANG),
        );
    }
    let (sys, pid) = refresh_pid(pid_u32)?;
    let proc_ = sys.process(pid)?;
    if proc_.status() == ProcessStatus::Zombie {
        return None;
    }
    let cmd: Vec<String> = proc_
        .cmd()
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    if cmd.is_empty() {
        None
    } else {
        Some(cmd)
    }
}

#[cfg(unix)]
fn group_id(pid_u32: u32) -> Option<i32> {
    nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid_u32 as i32)))
        .ok()
        .map(|p| p.as_raw())
}

#[cfg(not(unix))]
fn group_id(_pid_u32: u32) -> Option<i32> {
    None
}

/// Start time of a live process, in seconds since the UNIX epoch.
fn live_start_time(pid_u32: u32) -> Option<u64> {
    let (sys, pid) = refresh_pid(pid_u32)?;
    let proc_ = sys.process(pid)?;
    if proc_.status() == ProcessStatus::Zombie {
        return None;
    }
    let start = proc_.start_time();
    (start > 0).then_some(start)
}

fn live_process_matches(meta: &ProcMeta) -> bool {
    let Some(cmd) = live_cmdline(meta.pid) else {
        return false;
    };
    if cmd.len() <= 1 || meta.argv.len() <= 1 {
        return false;
    }
    let live_args = cmd[1..].join(" ");
    let rec_args = meta.argv[1..].join(" ");
    !rec_args.is_empty() && rec_args == live_args
}

/// Is the process behind this record still the one we spawned?
///
/// A pid alone proves nothing: after a reboot or a crash another process can
/// inherit the same number. Process groups are no better — launchd and other
/// daemons are session leaders, so a recycled pid often has `pgid == pid`
/// too. The process start time is what identifies it: the kernel never reuses
/// a pid while it lives, a pid can only be recycled by a process started
/// later, and `exec` does not change the start time. Legacy records without
/// one fall back to the command line.
fn identity_matches(meta: &ProcMeta) -> bool {
    if !is_alive_non_zombie(meta.pid) {
        return false;
    }
    match meta.start_time {
        Some(recorded) => live_start_time(meta.pid) == Some(recorded),
        None => live_process_matches(meta),
    }
}

/// When `CUTTLE_OWNER_PID` is set to a live pid, wrap `argv` so the child
/// exits once that owner dies. Used by tests: `cuttle up` detaches via
/// setsid, so a SIGKILL'd `cargo test` would otherwise leave stub-litellm /
/// temp controller stacks forever. Production leaves the env unset.
#[cfg(unix)]
fn argv_with_owner_watch(argv: &[String]) -> Vec<String> {
    let Ok(owner) = std::env::var("CUTTLE_OWNER_PID") else {
        return argv.to_vec();
    };
    if owner.parse::<u32>().is_err() || argv.is_empty() {
        return argv.to_vec();
    }
    let mut out = vec![
        "/bin/bash".into(),
        "-c".into(),
        // $1 = owner pid; remaining args are the real argv after shift.
        // After exec, $$ is still the server pid the watcher should signal.
        // Prefer an absolute interpreter; `exec "$@"` must not rely on PATH.
        // Redirect the watcher's noise so it cannot fill the child log.
        r#"owner="$1"; shift; main=$$; (while kill -0 "$owner" 2>/dev/null; do sleep 0.5; done; kill -TERM "$main" 2>/dev/null; sleep 1; kill -KILL "$main" 2>/dev/null) >/dev/null 2>&1 & exec "$@" || exit 127"#.into(),
        "cuttle-owner-watch".into(),
        owner,
    ];
    out.extend(argv.iter().cloned());
    out
}

#[cfg(not(unix))]
fn argv_with_owner_watch(argv: &[String]) -> Vec<String> {
    argv.to_vec()
}

pub fn spawn(
    name: &str,
    argv: &[String],
    env: Option<&HashMap<String, String>>,
) -> Result<ProcInfo> {
    anyhow::ensure!(!argv.is_empty(), "argv must not be empty");
    let rdir = run_dir();
    fs::create_dir_all(&rdir)?;
    let lpath = log_path(name);
    // Issue #81: bound the log before the new child starts appending.
    cap_child_log(&lpath);
    let log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lpath)
        .with_context(|| format!("open log {}", lpath.display()))?;
    let log_err = log_out.try_clone()?;

    let launch = argv_with_owner_watch(argv);
    let mut cmd = Command::new(&launch[0]);
    cmd.args(&launch[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    if let Some(extra) = env {
        for (k, v) in extra {
            cmd.env(k, v);
        }
    }

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {} ({})", name, argv[0]))?;
    let pid = child.id();
    let started_ts = now_ts();
    // The identity signal. Give the kernel a moment to publish the new
    // process; without it the child would be re-adopted by argv only.
    let mut start_time = None;
    for _ in 0..20 {
        start_time = live_start_time(pid);
        if start_time.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Record the logical argv (not the bash watch wrapper) so adopt/refresh
    // still describe the intended child after exec.
    let info = ProcInfo {
        pid,
        argv: argv.to_vec(),
        started_ts,
    };
    let meta = ProcMeta {
        pid,
        argv: info.argv.clone(),
        started_ts,
        pgid: if cfg!(unix) { Some(pid as i32) } else { None },
        start_time,
    };
    fs::write(meta_path(name), serde_json::to_string(&meta)?)?;
    Ok(info)
}

pub fn running(name: &str) -> bool {
    // Issue #81: TUI/controller health poll — same periodic touch as `owned`.
    cap_child_log(&log_path(name));
    let Some(meta) = read_meta(name) else {
        return false;
    };
    identity_matches(&meta)
}

pub fn running_pid(pid: u32) -> bool {
    is_alive_non_zombie(pid)
}

pub fn owned(name: &str) -> bool {
    // Issue #81: the daemon polls this per child — the periodic touch that
    // bounds a long-running child's log.
    cap_child_log(&log_path(name));
    let Some(meta) = read_meta(name) else {
        return false;
    };
    identity_matches(&meta)
}

/// Drop a record that does not describe a live child, so a stale pid can
/// never be adopted (or shown) again.
pub fn forget(name: &str) {
    let _ = fs::remove_file(meta_path(name));
}

pub fn refresh_meta(name: &str) -> Option<ProcInfo> {
    let mut meta = read_meta(name)?;
    let live = live_cmdline(meta.pid)?;
    meta.argv = live.clone();
    if meta.start_time.is_none() {
        meta.start_time = live_start_time(meta.pid);
    }
    if let Ok(json) = serde_json::to_string(&meta) {
        let _ = fs::write(meta_path(name), json);
    }
    Some(ProcInfo {
        pid: meta.pid,
        argv: live,
        started_ts: meta.started_ts,
    })
}

/// Which mechanism serialises a cluster-file style exclusive lock.
///
/// `Flock` is a blocking advisory lock that the kernel releases on process
/// death; it exists only where libc provides it (unix). Every other OS must
/// fail closed with the portable create_new lockfile below — never a no-op
/// that lets concurrent editors interleave (issue #1, fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockDecision {
    Flock,
    CreateNewLockfile,
}

/// Pure lock-mechanism decision, testable on any host. unix with flock gets
/// [`LockDecision::Flock`]; everything else gets the portable
/// `CreateNewLockfile` fallback. Call site to wire (not in this file):
/// `cluster_edit.rs` `EditLock` — its `#[cfg(not(unix))]` branch is currently
/// a no-op `Ok(Self)`; it should call [`try_lock_file_exclusive`] and return
/// an error when the lock cannot be taken.
pub fn lock_fallback_decision(has_flock: bool, os: &str) -> LockDecision {
    if has_flock && os != "windows" {
        LockDecision::Flock
    } else {
        LockDecision::CreateNewLockfile
    }
}

/// A held portable lockfile. The lock is the file's existence; the guard
/// removes it on drop. A hard kill leaves the file behind — manual cleanup,
/// no kernel auto-release.
pub struct FileLockGuard {
    _file: fs::File,
    path: PathBuf,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Fail-closed cross-platform exclusive lock: `create_new` succeeds only
/// when the lockfile does not exist yet, on unix and Windows alike, with no
/// extra dependency. `None` means the lock is held — callers must refuse,
/// not proceed.
///
/// Portable stand-in for the `flock` in `cluster_edit.rs` `EditLock`, which
/// on Windows is a no-op today. Guaranteed: mutual exclusion while the guard
/// is held, on every OS cuttle builds for. Not guaranteed: crash cleanup or
/// blocking-wait semantics.
pub fn try_lock_file_exclusive(path: &Path) -> Option<FileLockGuard> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .ok()
        .map(|file| FileLockGuard {
            _file: file,
            path: path.to_path_buf(),
        })
}

/// Can this OS answer *who* is listening on a port?
///
/// [`pid_listening_on`] uses lsof (present on macOS and most Linux installs)
/// and falls back to `/proc/net/tcp` on Linux. Windows has neither, so it
/// returns `None` there — "cannot verify", never "no listener". Callers must
/// treat `None` on an OS without listener identity as unverifiable, not as
/// the port being free (issue #1, fail-closed).
pub fn listener_identity_available() -> bool {
    listener_identity_decision(std::env::consts::OS)
}

/// Pure form of [`listener_identity_available`], testable on any host.
pub fn listener_identity_decision(os: &str) -> bool {
    os != "windows"
}

/// Best-effort pid listening on a loopback port. lsof is present on macOS and
/// most Linux installs; on Linux without it, fall back to /proc/net/tcp.
/// `None` means "no listener found" on unix, but on Windows it means
/// "cannot verify" (no lsof, no /proc) — check [`listener_identity_available`]
/// before treating `None` as a free port.
pub fn pid_listening_on(port: u16) -> Option<u32> {
    let out = std::process::Command::new("lsof")
        .args([
            "-nP",
            &format!("-iTCP:{port}"),
            "-sTCP:LISTEN",
            "-t",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let line = line.trim();
        if let Ok(pid) = line.parse::<u32>() {
            return Some(pid);
        }
    }
    pid_listening_on_from_proc(port)
}

#[cfg(target_os = "linux")]
fn pid_listening_on_from_proc(port: u16) -> Option<u32> {
    use std::fs;
    // Listening sockets for 127.0.0.1:<port> / 0.0.0.0:<port> in /proc/net/tcp.
    let hex_port = format!("{:04X}", port);
    let inode = {
        let text = fs::read_to_string("/proc/net/tcp").ok()?;
        let mut inode = None;
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 {
                continue;
            }
            let local = cols[1];
            let state = cols[3];
            if state != "0A" {
                continue; // LISTEN
            }
            let Some((_, p)) = local.split_once(':') else { continue };
            if p.eq_ignore_ascii_case(&hex_port) {
                inode = Some(cols[9].to_string());
                break;
            }
        }
        inode?
    };
    let target = format!("socket:[{inode}]");
    for entry in fs::read_dir("/proc").ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else { continue };
        for fd in fds.flatten() {
            if let Ok(link) = fs::read_link(fd.path()) {
                if link.to_string_lossy() == target {
                    return Some(pid);
                }
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn pid_listening_on_from_proc(_port: u16) -> Option<u32> {
    None
}

/// Does the live command line of `pid` match the argv a child was spawned
/// with? This identifies our own processes even when their metadata is gone:
/// the command line is what the OS guarantees, the metadata file is a cache.
pub fn pid_matches_argv(pid: u32, argv: &[String]) -> bool {
    let Some(cmd) = live_cmdline(pid) else {
        return false;
    };
    if argv.len() <= 1 || cmd.len() <= 1 {
        return false;
    }
    cmd[1..].join(" ") == argv[1..].join(" ")
}

/// Stop a pid and, when it leads its own process group, everything in that
/// group. SIGTERM first, SIGKILL after the timeout.
pub fn stop_pid(pid: u32, timeout: Duration) -> bool {
    #[cfg(unix)]
    {
        use nix::sys::signal::{kill, killpg, Signal};
        use nix::unistd::Pid as NixPid;
        if !is_alive_non_zombie(pid) {
            return false;
        }
        let nix_pid = NixPid::from_raw(pid as i32);
        match group_id(pid) {
            Some(pg) if pg == pid as i32 => {
                let _ = killpg(nix_pid, Signal::SIGTERM);
            }
            _ => {
                let _ = kill(nix_pid, Signal::SIGTERM);
            }
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline && is_alive_non_zombie(pid) {
            std::thread::sleep(Duration::from_millis(50));
        }
        if is_alive_non_zombie(pid) {
            let _ = kill(nix_pid, Signal::SIGKILL);
            std::thread::sleep(Duration::from_millis(200));
        }
        !is_alive_non_zombie(pid)
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, timeout);
        false
    }
}

pub fn adopt(name: &str) -> Option<ProcInfo> {
    let meta = read_meta(name)?;
    if !identity_matches(&meta) {
        return None;
    }
    Some(ProcInfo {
        pid: meta.pid,
        argv: meta.argv,
        started_ts: meta.started_ts,
    })
}

pub fn alive(name: &str) -> bool {
    adopt(name).is_some()
}

pub fn stop(name: &str, timeout: Duration) -> bool {
    if let Some(meta) = read_meta(name) {
        if identity_matches(&meta) {
            #[cfg(unix)]
            {
                use nix::sys::signal::{kill, killpg, Signal};
                use nix::unistd::Pid as NixPid;
                let nix_pid = NixPid::from_raw(meta.pid as i32);
                // Only signal the group when the live group is still the one
                // recorded at spawn. A recycled or reparented process must be
                // signalled on its pid alone — never on a borrowed group.
                let recorded_group = meta.pgid.filter(|pg| group_id(meta.pid) == Some(*pg));
                let signal_tree = |sig: Signal| {
                    if let Some(pg) = recorded_group {
                        if killpg(NixPid::from_raw(pg), sig).is_err() {
                            let _ = kill(nix_pid, sig);
                        }
                    } else {
                        let _ = kill(nix_pid, sig);
                    }
                };

                signal_tree(Signal::SIGTERM);
                let deadline = Instant::now() + timeout;
                while Instant::now() < deadline && is_alive_non_zombie(meta.pid) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if is_alive_non_zombie(meta.pid) {
                    signal_tree(Signal::SIGKILL);
                    let kill_deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < kill_deadline && is_alive_non_zombie(meta.pid) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
        let _ = fs::remove_file(meta_path(name));
    }
    !running(name)
}

pub fn processes() -> HashMap<String, ProcInfo> {
    let mut out = HashMap::new();
    let Ok(entries) = fs::read_dir(run_dir()) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Some(info) = adopt(stem) {
                    out.insert(stem.to_string(), info);
                }
            }
        }
    }
    out
}

pub fn log_tail(name: &str, max_bytes: usize) -> String {
    let path = log_path(name);
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(max_bytes);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

pub fn check_binary_exists(bin: &str) -> bool {
    let p = Path::new(bin);
    p.exists() || which::which(bin).is_ok()
}

#[cfg(test)]
mod windows_fail_closed_tests {
    use super::*;

    #[test]
    fn lock_decision_falls_back_to_create_new_without_flock_or_on_windows() {
        assert_eq!(lock_fallback_decision(true, "macos"), LockDecision::Flock);
        assert_eq!(lock_fallback_decision(true, "linux"), LockDecision::Flock);
        assert_eq!(
            lock_fallback_decision(false, "macos"),
            LockDecision::CreateNewLockfile
        );
        assert_eq!(
            lock_fallback_decision(true, "windows"),
            LockDecision::CreateNewLockfile
        );
        assert_eq!(
            lock_fallback_decision(false, "windows"),
            LockDecision::CreateNewLockfile
        );
    }

    #[test]
    fn listener_identity_is_unavailable_on_windows_only() {
        assert!(listener_identity_decision("macos"));
        assert!(listener_identity_decision("linux"));
        assert!(!listener_identity_decision("windows"));
        // The live helper agrees with the pure decision for this host.
        assert_eq!(
            listener_identity_available(),
            listener_identity_decision(std::env::consts::OS)
        );
    }

    #[test]
    fn try_lock_file_exclusive_is_mutually_exclusive_and_released_on_drop() {
        let dir = tempfile::TempDir::new().unwrap();
        let lock = dir.path().join("cluster.yaml.lock");
        let guard = try_lock_file_exclusive(&lock).expect("first lock must succeed");
        assert!(
            try_lock_file_exclusive(&lock).is_none(),
            "a second lock must fail closed while the first is held"
        );
        drop(guard);
        assert!(
            try_lock_file_exclusive(&lock).is_some(),
            "the lock must be released when the guard drops"
        );
    }
}
