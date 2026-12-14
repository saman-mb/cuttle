use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashMap;
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::proc;

pub const SERVICE_ID: &str = "com.cuttle.daemon";

#[derive(Debug, Clone)]
pub struct Child {
    pub name: String,
    pub argv: Vec<String>,
    pub port: u16,
    pub health_path: String,
    pub env: HashMap<String, String>,
}

impl Child {
    pub fn new(name: impl Into<String>, argv: Vec<String>, port: u16) -> Self {
        Self {
            name: name.into(),
            argv,
            port,
            health_path: "/healthz".to_string(),
            env: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartResult {
    pub started: Vec<String>,
    pub adopted: Vec<String>,
    pub unhealthy: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopResult {
    pub stopped: Vec<String>,
    pub not_running: Vec<String>,
    /// Ports that are held but whose listener cannot be identified on this
    /// OS (Windows: no lsof, no /proc). `down` must never fold these into
    /// `not_running` — that would claim a possibly-live child is free
    /// (issue #1, fail-closed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverifiable: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildStatus {
    pub alive: bool,
    pub pid: Option<u32>,
    pub port: u16,
    pub healthy: bool,
    /// Pid listening on the child's port that the daemon does not track.
    /// Set only when the child itself is not alive: a stale copy left behind
    /// after a crash, or another program that took the port (issue #36).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untracked_pid: Option<u32>,
    /// True when the child is alive but was started from a binary older
    /// than the one on disk — the fix is `cuttle apply`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale_binary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub cluster: String,
    pub children: HashMap<String, ChildStatus>,
}

pub fn port_in_use(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

/// Pure classification of an untracked child's port, testable on any host:
/// when the port is held, we did not identify the owner, and this OS cannot
/// answer who holds it, the answer is [`UntrackedPortState::Unverifiable`]
/// — never "free"/"not running" (issue #1, fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntrackedPortState {
    /// Port free, owner identified, or the OS can answer — normal logic applies.
    Answerable,
    /// Port held but this OS cannot identify the listener.
    Unverifiable,
}

pub fn untracked_port_state(
    port_in_use: bool,
    owner: Option<u32>,
    identity_available: bool,
) -> UntrackedPortState {
    if port_in_use && owner.is_none() && !identity_available {
        UntrackedPortState::Unverifiable
    } else {
        UntrackedPortState::Answerable
    }
}

/// True when the on-disk binary is strictly newer than the process start
/// time, with a 1s grace for filesystem timestamp granularity. An unknown
/// mtime (missing or unreadable binary) is never stale.
pub fn binary_newer_than_ts(mtime_secs: Option<f64>, started_ts: f64) -> bool {
    mtime_secs.is_some_and(|mtime| mtime > started_ts + 1.0)
}

/// Stats `argv0` (expanding `~`, ignoring errors) and reports whether the
/// binary on disk is newer than the child's start time.
fn binary_newer_than(argv0: &str, started_ts: f64) -> bool {
    binary_newer_than_ts(binary_mtime(argv0), started_ts)
}

fn binary_mtime(argv0: &str) -> Option<f64> {
    let modified = fs::metadata(proc::expand_tilde(argv0))
        .ok()?
        .modified()
        .ok()?;
    modified
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

fn health_ok(port: u16, path: &str, timeout: Duration) -> bool {
    use std::io::{Read, Write};
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.lines().next().is_some_and(|line| {
        line.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .is_some_and(|status| (200..300).contains(&status))
    })
}

pub fn load_env_file(path: impl AsRef<Path>) -> HashMap<String, String> {
    let mut env = HashMap::new();
    let Ok(text) = fs::read_to_string(path.as_ref()) else {
        return env;
    };
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let val = v.trim().trim_matches(|c| c == '\'' || c == '"').to_string();
            env.insert(k.trim().to_string(), val);
        }
    }
    env
}

/// The exact install command `ensure_litellm_installed` runs — and prints
/// before running it. Never install silently (issue #58).
pub const LITELLM_INSTALL_CMD: &str = "uv tool install 'litellm[proxy]'";
const LITELLM_INSTALL_URL: &str = "https://docs.litellm.ai/docs/proxy/quick_start";

/// `CUTTLE_NO_AUTO_INSTALL=1` (or `true`) keeps the hard error instead of
/// installing litellm on first run. CI sets this.
pub fn litellm_auto_install_enabled() -> bool {
    !std::env::var("CUTTLE_NO_AUTO_INSTALL")
        .ok()
        .is_some_and(|v| v.trim() == "1" || v.eq_ignore_ascii_case("true"))
}

/// Issue #58: make `resolve_litellm_bin()` resolve to a real binary before
/// the stack is built, so a fresh machine needs no separate LiteLLM step.
///
/// Returns `Ok(None)` when litellm was already resolvable, `Ok(Some(cmd))`
/// when it ran the install (the command is printed first — no silent network
/// installs). With `uv` on PATH it runs `uv tool install 'litellm[proxy]'`,
/// re-resolves, and verifies. `CUTTLE_LITELLM_BIN` is a pinned path: a pin
/// that does not exist is an error, never something auto-install "fixes"
/// somewhere else. `CUTTLE_NO_AUTO_INSTALL=1` keeps the old hard error.
pub fn ensure_litellm_installed() -> Result<Option<String>> {
    if proc::check_binary_exists(&resolve_litellm_bin()) {
        return Ok(None);
    }
    if let Ok(pinned) = std::env::var("CUTTLE_LITELLM_BIN") {
        if !pinned.trim().is_empty() {
            return Err(anyhow!(
                "CUTTLE_LITELLM_BIN points at '{pinned}' which does not exist"
            ));
        }
    }
    if !litellm_auto_install_enabled() {
        return Err(anyhow!(
            "litellm is not installed — cuttle-litellm cannot start. Install it with: \
             {LITELLM_INSTALL_CMD} (see {LITELLM_INSTALL_URL}). \
             Auto-install is disabled by CUTTLE_NO_AUTO_INSTALL."
        ));
    }
    let uv = which::which("uv").map_err(|_| anyhow!(
        "litellm is not installed and `uv` is not on PATH. Install litellm with: \
         {LITELLM_INSTALL_CMD} — uv itself: https://docs.astral.sh/uv/getting-started/installation/ \
         (litellm is also documented standalone: {LITELLM_INSTALL_URL})"
    ))?;
    println!("litellm is not installed — running: {LITELLM_INSTALL_CMD}");
    let out = Command::new(&uv)
        .args(["tool", "install", "litellm[proxy]"])
        .output()
        .map_err(|e| anyhow!("could not run `{LITELLM_INSTALL_CMD}`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut lines: Vec<&str> = stderr.lines().collect();
        let tail = lines.split_off(lines.len().saturating_sub(5)).join("\n");
        return Err(anyhow!(
            "`{LITELLM_INSTALL_CMD}` failed ({}). Last lines:\n{tail}",
            out.status
        ));
    }
    let bin = resolve_litellm_bin();
    anyhow::ensure!(
        proc::check_binary_exists(&bin),
        "`{LITELLM_INSTALL_CMD}` finished but litellm still does not resolve — \
         check that `~/.local/bin` is on PATH, or set CUTTLE_LITELLM_BIN"
    );
    println!("litellm installed: {bin}");
    Ok(Some(LITELLM_INSTALL_CMD.to_string()))
}

pub fn resolve_litellm_bin() -> String {
    if let Ok(v) = std::env::var("CUTTLE_LITELLM_BIN") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(found) = which::which("litellm") {
        return found.to_string_lossy().into_owned();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("litellm");
            if sibling.exists() {
                return sibling.to_string_lossy().into_owned();
            }
        }
    }
    let home_bin = proc::home_dir().join(".local").join("bin").join("litellm");
    if home_bin.exists() {
        return home_bin.to_string_lossy().into_owned();
    }
    let brew_bin = PathBuf::from("/opt/homebrew/bin/litellm");
    if brew_bin.exists() {
        return brew_bin.to_string_lossy().into_owned();
    }
    "litellm".to_string()
}

pub fn cluster_ports(cluster_path: Option<&Path>) -> (u16, u16, u16) {
    let (mut router, mut controller, mut litellm) = (4000u16, 8099u16, 4001u16);
    if let Some(path) = cluster_path {
        if path.exists() {
            if let Ok(text) = fs::read_to_string(path) {
                if let Ok(data) = serde_yaml_ng::from_str::<YamlValue>(&text) {
                    if let Some(gw) = data.get("gateway").and_then(|v| v.as_mapping()) {
                        if let Some(p) = gw.get(YamlValue::from("port")).and_then(|v| v.as_u64()) {
                            router = p as u16;
                        }
                        if let Some(p) = gw
                            .get(YamlValue::from("controller_port"))
                            .and_then(|v| v.as_u64())
                        {
                            controller = p as u16;
                        }
                        if let Some(p) = gw
                            .get(YamlValue::from("litellm_port"))
                            .and_then(|v| v.as_u64())
                        {
                            litellm = p as u16;
                        }
                    }
                }
            }
        }
    }
    (router, controller, litellm)
}

/// Resolve the rendered directory to an absolute path.
///
/// The launchd plist sets `WorkingDirectory` to the cluster directory, so a
/// relative `rendered/` resolves there. Started by hand from anywhere else it
/// must not hand LiteLLM a relative `--config` path (it would not find the file).
fn resolve_rendered_dir(rendered_dir: &Path, cluster_dir: &Path) -> PathBuf {
    match fs::canonicalize(rendered_dir) {
        Ok(p) => p,
        Err(_) if rendered_dir.is_absolute() => rendered_dir.to_path_buf(),
        Err(_) => cluster_dir.join(rendered_dir),
    }
}

pub fn default_children(
    cluster_path: impl AsRef<Path>,
    rendered_dir: impl AsRef<Path>,
    router_port: u16,
    controller_port: u16,
    litellm_port: u16,
) -> Vec<Child> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "cuttle".to_string());
    let litellm_bin = resolve_litellm_bin();
    let cluster = fs::canonicalize(cluster_path.as_ref())
        .unwrap_or_else(|_| cluster_path.as_ref().to_path_buf());
    let cluster_str = cluster.to_string_lossy().into_owned();
    let cluster_dir = cluster.parent().unwrap_or_else(|| Path::new("."));
    let rendered = resolve_rendered_dir(rendered_dir.as_ref(), cluster_dir);
    let litellm_config = rendered.join("litellm.yaml").to_string_lossy().into_owned();

    // Env → ~/.cuttle/master.key → legacy gateway.master_key (issue #22).
    let master_key = crate::schema::resolve_master_key(Some(&cluster))
        .map(|r| r.key)
        .unwrap_or_default();

    let extra_env = load_env_file(cluster_dir.join(".env"));
    let mut litellm_env = extra_env.clone();
    if !master_key.is_empty() {
        litellm_env.insert("LITELLM_MASTER_KEY".into(), master_key);
    }

    let mut router_env = extra_env;
    router_env.insert(
        "CONTROLLER_URL".into(),
        format!("http://127.0.0.1:{controller_port}"),
    );

    vec![
        Child {
            name: "cuttle-controller".into(),
            argv: vec![
                exe.clone(),
                "controller".into(),
                "--site".into(),
                cluster_str.clone(),
                "--host".into(),
                "0.0.0.0".into(),
                "--port".into(),
                controller_port.to_string(),
            ],
            port: controller_port,
            health_path: "/healthz".into(),
            env: HashMap::new(),
        },
        Child {
            name: "cuttle-litellm".into(),
            argv: vec![
                litellm_bin,
                "--config".into(),
                litellm_config,
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                litellm_port.to_string(),
                "--num_workers".into(),
                "1".into(),
            ],
            port: litellm_port,
            health_path: "/health/liveliness".into(),
            env: litellm_env,
        },
        Child {
            name: "cuttle-router".into(),
            argv: vec![
                exe,
                "router".into(),
                cluster_str,
                "--litellm".into(),
                format!("http://127.0.0.1:{litellm_port}"),
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                router_port.to_string(),
            ],
            port: router_port,
            health_path: "/healthz".into(),
            env: router_env,
        },
    ]
}

// ---------------------------------------------------------------------------
// Issue #96: foreign controller/router stacks (orphan accumulation)
// ---------------------------------------------------------------------------

/// A live `cuttle controller`/`cuttle router` process that belongs to a
/// *different* cluster path than the stack we are starting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignStack {
    pub pid: u32,
    /// "controller" or "router".
    pub role: String,
    /// The `--site` value from its command line.
    pub site: String,
}

/// Is this command line one of our stack child processes? Returns the role.
pub fn is_cuttle_stack_role(argv: &[String]) -> Option<String> {
    match argv.get(1)?.as_str() {
        "controller" | "router" => Some(argv[1].clone()),
        _ => None,
    }
}

/// The `--site` argument of a stack command line, if present.
pub fn cuttle_stack_site(argv: &[String]) -> Option<String> {
    argv.iter()
        .position(|a| a == "--site")
        .and_then(|i| argv.get(i + 1))
        .cloned()
}

/// If this stack command line belongs to a cluster path other than
/// `our_cluster`, describe it as a foreign stack.
pub fn foreign_stack_for(argv: &[String], pid: u32, our_cluster: &Path) -> Option<ForeignStack> {
    let role = is_cuttle_stack_role(argv)?;
    let site = cuttle_stack_site(argv)?;
    let site_path = PathBuf::from(&site);
    let site = fs::canonicalize(&site_path).unwrap_or(site_path);
    let ours = fs::canonicalize(our_cluster).unwrap_or_else(|_| our_cluster.to_path_buf());
    if site == ours {
        return None;
    }
    Some(ForeignStack {
        pid,
        role,
        site: site.to_string_lossy().into_owned(),
    })
}

/// Which of the given live command lines are cuttle controller/router stacks
/// foreign to us: a different cluster path, and not one of `our_children`
/// (those are handled by the track/adopt logic in `start_children`).
///
/// Refuse, never adopt: a stack from another cluster path was rendered from
/// a different config (ports, master key, models). Adopting it would have
/// this daemon stop/start processes whose argv and config it cannot
/// reconcile, and both sites' supervisors would fight over the same pids.
/// Reporting the pid + site and refusing cannot make the machine worse.
pub fn classify_foreign_stacks(
    our_cluster: &Path,
    our_children: &[Child],
    candidates: impl IntoIterator<Item = (u32, Vec<String>)>,
) -> Vec<ForeignStack> {
    let mut out = Vec::new();
    for (pid, argv) in candidates {
        if our_children.iter().any(|c| c.argv == argv) {
            continue;
        }
        if let Some(stack) = foreign_stack_for(&argv, pid, our_cluster) {
            out.push(stack);
        }
    }
    out
}

/// Snapshot of live cuttle controller/router command lines machine-wide
/// (sysinfo is already a dependency; no new proc helper needed).
pub fn cuttle_stack_processes() -> Vec<(u32, Vec<String>)> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    sys.processes()
        .iter()
        .filter_map(|(pid, p)| {
            let argv: Vec<String> = p
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
            is_cuttle_stack_role(&argv).map(|_| (pid.as_u32(), argv))
        })
        .collect()
}

/// Error when a child's port is held by a cuttle stack from a different
/// cluster path. Refuse, never adopt — see `classify_foreign_stacks`.
pub fn foreign_stack_port_error(port: u16, child_name: &str, stack: &ForeignStack) -> String {
    format!(
        "port {} is held by pid {} — a cuttle {} from another cluster path ({}). \
         cuttle will not run a second stack next to it; stop it (`kill {}`) or move \
         {} to its own ports",
        port, stack.pid, stack.role, stack.site, stack.pid, child_name
    )
}

/// Issue #96: drop run-dir records whose process identity does not match —
/// the pid was recycled by an unrelated process, the child crashed, or the
/// machine rebooted. Without this a stale record can be adopted (or shown
/// live by `status`) as if the child were still tracked.
pub fn forget_stale_records(children: &[Child]) {
    for child in children {
        if proc::recorded_pid(&child.name).is_some() && !proc::owned(&child.name) {
            proc::forget(&child.name);
        }
    }
}

pub struct Daemon {
    pub cluster_path: PathBuf,
    pub children: Vec<Child>,
}

impl Daemon {
    pub fn new(
        cluster_path: impl AsRef<Path>,
        children: Option<Vec<Child>>,
        rendered_dir: impl AsRef<Path>,
    ) -> Self {
        let cpath = cluster_path.as_ref().to_path_buf();
        let resolved_children = match children {
            Some(c) => c,
            None => {
                let (rp, cp, lp) = cluster_ports(Some(&cpath));
                default_children(&cpath, rendered_dir, rp, cp, lp)
            }
        };
        Self {
            cluster_path: cpath,
            children: resolved_children,
        }
    }

    /// Issue #96, non-blocking half: report live cuttle controller/router
    /// stacks from other cluster paths. Collision cases refuse inside
    /// `start_children` (`foreign_stack_port_error`); non-colliding ones only
    /// warn — a hard machine-wide refuse would make `up` unusable on any
    /// machine that already accumulated orphans (the issue #96 state).
    fn warn_foreign_stacks(&self, machine: &[(u32, Vec<String>)]) {
        let foreign = classify_foreign_stacks(
            &self.cluster_path,
            &self.children,
            machine.iter().cloned(),
        );
        if foreign.is_empty() {
            return;
        }
        let listed: Vec<String> = foreign
            .iter()
            .map(|s| format!("pid {} ({} --site {})", s.pid, s.role, s.site))
            .collect();
        eprintln!(
            "warning: other cuttle stacks are running on this machine: {}. \
             They belong to different cluster paths — reap them if they are stale (`kill <pid>`).",
            listed.join(", ")
        );
    }

    pub fn start_children(&self, wait_s: f64) -> StartResult {
        // One machine-wide snapshot of cuttle stack command lines: used to
        // refuse a stranger holding our port (issue #96) and to warn about
        // the rest.
        let machine = cuttle_stack_processes();
        self.warn_foreign_stacks(&machine);
        // Issue #96: pidfiles from previous boots whose pid was recycled or
        // whose process died are dropped before anything can adopt them.
        forget_stale_records(&self.children);
        for child in &self.children {
            let bin = &child.argv[0];
            if !proc::check_binary_exists(bin) {
                return StartResult {
                    started: vec![],
                    adopted: vec![],
                    unhealthy: vec![],
                    error: Some(format!(
                        "{bin} is not installed — {} cannot start. Install it with: {LITELLM_INSTALL_CMD} ({LITELLM_INSTALL_URL}); `cuttle up` installs it automatically unless CUTTLE_NO_AUTO_INSTALL=1",
                        child.name
                    )),
                };
            }
        }

        let mut started = Vec::new();
        let mut adopted = Vec::new();

        for child in &self.children {
            if proc::owned(&child.name) {
                adopted.push(child.name.clone());
                continue;
            }
            if port_in_use(child.port) {
                // The port is held but the child is not tracked: if the
                // listener's command line is ours, the metadata was lost
                // (daemon restart, rewritten files) — stop the stale process
                // and start a fresh one in its place.
                let owner = proc::pid_listening_on(child.port);
                let ours = owner
                    .map(|pid| proc::pid_matches_argv(pid, &child.argv))
                    .unwrap_or(false);
                if ours {
                    if let Some(pid) = owner {
                        proc::stop_pid(pid, Duration::from_secs(10));
                    }
                    // Wait for the socket to be released.
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline && port_in_use(child.port) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if port_in_use(child.port) {
                        return StartResult {
                            started,
                            adopted,
                            unhealthy: vec![],
                            error: Some(format!(
                                "port {} is still held after stopping the stale {} process",
                                child.port, child.name
                            )),
                        };
                    }
                } else {
                    // Issue #96: a cuttle stack from another cluster path
                    // holding our port refuses by name — never run (or adopt)
                    // a second stack next to it.
                    if let Some(pid) = owner {
                        if let Some((_, argv)) = machine.iter().find(|(p, _)| *p == pid) {
                            if let Some(stack) =
                                foreign_stack_for(argv, pid, &self.cluster_path)
                            {
                                return StartResult {
                                    started,
                                    adopted,
                                    unhealthy: vec![],
                                    error: Some(foreign_stack_port_error(
                                        child.port,
                                        &child.name,
                                        &stack,
                                    )),
                                };
                            }
                        }
                    }
                    // Fail closed on the error text too: where listener
                    // identity cannot be answered (Windows), say so rather
                    // than implying we looked and found only "some process"
                    // (issue #1).
                    let who = match owner {
                        Some(pid) => format!("pid {pid}"),
                        None if proc::listener_identity_available() => {
                            "an unidentified process".to_string()
                        }
                        None => "an unidentified process — this OS cannot answer \
                                 who holds the port, and cuttle will not assume \
                                 the port is free"
                            .to_string(),
                    };
                    return StartResult {
                        started,
                        adopted,
                        unhealthy: vec![],
                        error: Some(format!(
                            "port {} is already in use by {who} and {} is not running under cuttle — stop it or change the port",
                            child.port, child.name
                        )),
                    };
                }
            }
            let env = if child.env.is_empty() {
                None
            } else {
                Some(&child.env)
            };
            if let Err(err) = proc::spawn(&child.name, &child.argv, env) {
                return StartResult {
                    started,
                    adopted,
                    unhealthy: vec![],
                    error: Some(err.to_string()),
                };
            }
            started.push(child.name.clone());
        }

        let deadline = Instant::now() + Duration::from_secs_f64(wait_s.max(0.0));
        let mut pending: Vec<&Child> = self
            .children
            .iter()
            .filter(|c| !health_ok(c.port, &c.health_path, Duration::from_secs(2)))
            .collect();
        while !pending.is_empty() && Instant::now() < deadline {
            pending.retain(|c| !health_ok(c.port, &c.health_path, Duration::from_secs(2)));
            if !pending.is_empty() {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        let unhealthy: Vec<String> = pending.into_iter().map(|c| c.name.clone()).collect();
        if unhealthy.is_empty() {
            for child in &self.children {
                proc::refresh_meta(&child.name);
            }
        }
        let error = if unhealthy.is_empty() {
            None
        } else {
            Some(format!("children did not become healthy: {}", unhealthy.join(", ")))
        };
        StartResult {
            started,
            adopted,
            unhealthy,
            error,
        }
    }

    pub fn stop_children(&self) -> StopResult {
        let mut stopped = Vec::new();
        let mut not_running = Vec::new();
        let mut unverifiable = Vec::new();
        for child in &self.children {
            if proc::owned(&child.name) {
                proc::stop(&child.name, Duration::from_secs(10));
                stopped.push(child.name.clone());
                continue;
            }
            // Not tracked, but still listening with our command line: the
            // metadata was lost. Leave it running and `down` would lie.
            let owner = proc::pid_listening_on(child.port);
            let ours = owner
                .map(|pid| proc::pid_matches_argv(pid, &child.argv))
                .unwrap_or(false);
            if ours {
                if let Some(pid) = owner {
                    proc::stop_pid(pid, Duration::from_secs(10));
                }
                stopped.push(child.name.clone());
            } else if untracked_port_state(
                port_in_use(child.port),
                owner,
                proc::listener_identity_available(),
            ) == UntrackedPortState::Unverifiable
            {
                // Windows: the port is held and the OS cannot answer who
                // holds it — reporting "not running" would claim a
                // possibly-live child is free (issue #1, fail-closed).
                unverifiable.push(child.name.clone());
            } else {
                not_running.push(child.name.clone());
            }
        }
        StopResult {
            stopped,
            not_running,
            unverifiable,
        }
    }

    pub fn status(&self) -> DaemonStatus {
        let mut children = HashMap::new();
        for child in &self.children {
            let info = proc::adopt(&child.name);
            let alive = proc::owned(&child.name);
            let pid = if alive {
                info.as_ref().map(|i| i.pid)
            } else {
                // A stale record must not surface as a live pid.
                None
            };
            let untracked_pid = if alive {
                None
            } else {
                proc::pid_listening_on(child.port).filter(|_| !proc::owned(&child.name))
            };
            // A running child built from an older binary than the one on disk
            // needs a restart; only judge live children we have proc info for.
            let stale_binary = alive && info.as_ref().is_some_and(|i| {
                i.argv
                    .first()
                    .is_some_and(|argv0| binary_newer_than(argv0, i.started_ts))
            });
            children.insert(
                child.name.clone(),
                ChildStatus {
                    alive,
                    pid,
                    port: child.port,
                    healthy: health_ok(child.port, &child.health_path, Duration::from_secs(2)),
                    untracked_pid,
                    stale_binary,
                },
            );
        }
        DaemonStatus {
            cluster: self.cluster_path.to_string_lossy().into_owned(),
            children,
        }
    }

    pub async fn run_forever(&self, interval: Duration) {
        let mut backoff: HashMap<String, Instant> = HashMap::new();
        loop {
            for child in &self.children {
                if proc::owned(&child.name) {
                    continue;
                }
                let now = Instant::now();
                if let Some(until) = backoff.get(&child.name) {
                    if now < *until {
                        continue;
                    }
                }
                backoff.insert(child.name.clone(), now + Duration::from_secs(30));
                if port_in_use(child.port) {
                    let owner = proc::pid_listening_on(child.port);
                    let ours = owner
                        .map(|pid| proc::pid_matches_argv(pid, &child.argv))
                        .unwrap_or(false);
                    if !ours {
                        eprintln!(
                            "warning: port {} for {} is held by pid {} which cuttle does not own — not starting it",
                            child.port,
                            child.name,
                            owner.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
                        );
                    }
                    continue;
                }
                let env = if child.env.is_empty() {
                    None
                } else {
                    Some(&child.env)
                };
                let _ = proc::spawn(&child.name, &child.argv, env);
            }

            tokio::select! {
                _ = tokio::time::sleep(interval) => {},
                _ = shutdown_signal() => break,
            }
        }
    }
}

pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

/// Resolve the gateway master key (env → `~/.cuttle/master.key` → legacy
/// `gateway.master_key`). Only when nothing resolves does it generate a fresh
/// key — written to `~/.cuttle/master.key` (0600), never into cluster.yaml.
/// Signature kept stable for callers in cli.rs (issue #22).
pub fn ensure_master_key(cluster_path: impl AsRef<Path>) -> Result<String> {
    if let Ok(resolved) = crate::schema::resolve_master_key(Some(cluster_path.as_ref())) {
        return Ok(resolved.key);
    }
    let key = crate::schema::generate_master_key();
    crate::schema::write_master_key_file(&crate::schema::master_key_file_path(), &key)?;
    Ok(key)
}

pub fn cluster_path_file() -> PathBuf {
    proc::home_dir().join(".cuttle").join("cluster-path")
}

pub fn record_cluster_path(cluster_path: impl AsRef<Path>) -> Result<()> {
    let p = cluster_path_file();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let resolved = fs::canonicalize(cluster_path.as_ref())
        .unwrap_or_else(|_| cluster_path.as_ref().to_path_buf());
    fs::write(p, resolved.to_string_lossy().as_bytes())?;
    Ok(())
}

pub fn default_cluster_path() -> PathBuf {
    proc::home_dir().join(".cuttle").join("cluster.yaml")
}

pub fn resolve_cluster_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("CUTTLE_CLUSTER") {
        let candidate = PathBuf::from(explicit.trim());
        if candidate.exists() {
            return Some(candidate);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let local = cwd.join("cluster.yaml");
        if local.exists() {
            return Some(local);
        }
    }
    let recorded = cluster_path_file();
    if let Ok(text) = fs::read_to_string(recorded) {
        let candidate = PathBuf::from(text.trim());
        if candidate.exists() {
            return Some(candidate);
        }
    }
    let fallback = default_cluster_path();
    fallback.exists().then_some(fallback)
}

/// Which supervisor integration this OS gets, decided purely so the branch
/// is testable on any host (issue #1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceBackend {
    LaunchdAgent,
    SystemdUserUnit,
    /// No service integration exists for this OS (Windows). Nothing is
    /// installed; callers fail closed with an honest workaround message
    /// instead of pretending a unit was created.
    Unsupported,
}

/// macOS keeps launchd, Windows refuses honestly, and everything else keeps
/// the existing systemd user-unit path unchanged.
pub fn service_backend_decision(os: &str) -> ServiceBackend {
    match os {
        "macos" => ServiceBackend::LaunchdAgent,
        "windows" => ServiceBackend::Unsupported,
        _ => ServiceBackend::SystemdUserUnit,
    }
}

pub fn service_backend() -> ServiceBackend {
    service_backend_decision(std::env::consts::OS)
}

pub fn service_paths() -> (PathBuf, PathBuf) {
    // On Windows the returned unit path is never written: `install_service_with_ctl`
    // refuses before touching the filesystem (see ServiceBackend::Unsupported).
    let home = proc::home_dir();
    let logs = home.join(".cuttle").join("logs");
    if cfg!(target_os = "macos") {
        (
            home.join("Library")
                .join("LaunchAgents")
                .join(format!("{SERVICE_ID}.plist")),
            logs,
        )
    } else {
        (
            home.join(".config")
                .join("systemd")
                .join("user")
                .join("cuttle.service"),
            logs,
        )
    }
}

pub fn render_launchd_plist(cluster_dir: &str, exe: &str) -> String {
    let home = proc::home_dir();
    let logs = fs::canonicalize(home.join(".cuttle").join("logs"))
        .unwrap_or_else(|_| home.join(".cuttle").join("logs"));
    let logs_str = logs.to_string_lossy();
    let path_env = format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        home.display()
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{SERVICE_ID}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>daemon</string>
        <string>run</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key><string>{path_env}</string>
        <key>CUTTLE_LAUNCH_CONTEXT</key><string>launchd</string>
    </dict>
    <key>WorkingDirectory</key><string>{cluster_dir}</string>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>StandardOutPath</key><string>{logs_str}/cuttled.out</string>
    <key>StandardErrorPath</key><string>{logs_str}/cuttled.err</string>
</dict>
</plist>
"#
    )
}

pub fn render_systemd_unit(cluster_dir: &str, exe: &str) -> String {
    format!(
        r#"[Unit]
Description=cuttle daemon (native LLM control plane)
After=network-online.target

[Service]
Type=simple
WorkingDirectory={cluster_dir}
ExecStart={exe} daemon run
Restart=always
RestartSec=10
# The children are detached; stopping the unit must not take them with it.
KillMode=mixed
KillSignal=SIGTERM

[Install]
WantedBy=default.target
"#
    )
}

pub fn install_service_with_ctl(cluster_path: impl AsRef<Path>, run_ctl: bool) -> Result<i32> {
    // Windows: no service integration exists — fail closed with an honest
    // message and workaround instead of writing a systemd unit path nobody
    // reads (issue #1). Guaranteed: refuses, and the caller prints the
    // workaround as an error/warning. Not guaranteed: a cuttled Windows
    // service (none is invented).
    if service_backend() == ServiceBackend::Unsupported {
        return Err(anyhow!(
            "cuttled cannot be installed as a service on {}: cuttle has no Windows \
             service integration. Workaround: run `cuttle daemon run` in a terminal, \
             or schedule it at logon with Task Scheduler (schtasks /Create /SC ONLOGON \
             /TN cuttled /TR \"<path-to-cuttle> daemon run\").",
            std::env::consts::OS
        ));
    }
    let (path, logs) = service_paths();
    fs::create_dir_all(&logs)?;
    let content = render_unit(cluster_path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existed = path.exists();
    fs::write(&path, content)?;

    if !run_ctl {
        return Ok(0);
    }

    if cfg!(target_os = "macos") {
        #[cfg(unix)]
        let uid = nix::unistd::getuid().as_raw();
        #[cfg(not(unix))]
        let uid = 0u32;

        let pstr = path.to_string_lossy().into_owned();
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}"), &pstr])
            .output();
        let out = Command::new("launchctl")
            .args(["bootstrap", &format!("gui/{uid}"), &pstr])
            .output()?;
        if !out.status.success() {
            eprintln!(
                "warning: launchctl bootstrap: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let _ = Command::new("launchctl")
            .args(["kickstart", &format!("gui/{uid}/{SERVICE_ID}")])
            .output();
        println!(
            "cuttled installed as launchd agent: {} ({})",
            path.display(),
            if existed { "updated" } else { "created" }
        );
        println!("starts at login; logs in ~/.cuttle/logs/");
        return Ok(0);
    }

    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();
    let _ = Command::new("systemctl")
        .args(["--user", "enable", "--now", "cuttle"])
        .output();
    println!("cuttled installed as systemd user unit: {}", path.display());
    Ok(0)
}

pub fn uninstall_service_with_ctl(run_ctl: bool) -> Result<i32> {
    let (path, _logs) = service_paths();
    if !path.exists() {
        println!("no cuttled service installed");
        return Ok(0);
    }
    if run_ctl {
        if cfg!(target_os = "macos") {
            #[cfg(unix)]
            let uid = nix::unistd::getuid().as_raw();
            #[cfg(not(unix))]
            let uid = 0u32;
            let pstr = path.to_string_lossy().into_owned();
            let _ = Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}"), &pstr])
                .output();
        } else {
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", "cuttle"])
                .output();
        }
    }
    fs::remove_file(&path)?;
    println!("cuttled service removed (children and engines left as they are)");
    Ok(0)
}

pub fn install_service(cluster_path: impl AsRef<Path>) -> Result<i32> {
    install_service_with_ctl(cluster_path, true)
}

/// True when the user service is currently loaded/running. Asks the
/// supervisor rather than looking for the unit file: a deleted plist can still
/// leave a live KeepAlive job behind.
pub fn service_loaded() -> bool {
    if service_backend() == ServiceBackend::Unsupported {
        // No supervisor to ask on this OS (Windows) — an honest false,
        // not a failed `systemctl` probe that happens to look like false.
        return false;
    }
    if cfg!(target_os = "macos") {
        #[cfg(unix)]
        let uid = nix::unistd::getuid().as_raw();
        #[cfg(not(unix))]
        let uid = 0u32;
        return Command::new("launchctl")
            .args(["print", &format!("gui/{uid}/{SERVICE_ID}")])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    }
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "cuttle"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Stop the supervisor without removing it. This is the missing half of
/// `cuttle down`: with launchd's KeepAlive, a live supervisor immediately
/// respawns every child we just stopped.
pub fn stop_service() -> Result<()> {
    if !service_loaded() {
        return Ok(());
    }
    let (path, _) = service_paths();
    let out = if cfg!(target_os = "macos") {
        #[cfg(unix)]
        let uid = nix::unistd::getuid().as_raw();
        #[cfg(not(unix))]
        let uid = 0u32;
        let pstr = path.to_string_lossy().into_owned();
        Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}"), &pstr])
            .output()
    } else {
        Command::new("systemctl")
            .args(["--user", "stop", "cuttle"])
            .output()
    };
    let out = out.map_err(|e| anyhow!("could not stop the cuttled service: {e}"))?;
    if !out.status.success() {
        return Err(anyhow!(
            "could not stop the cuttled service: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// True when the installed unit file matches what would be rendered now.
/// A stale definition means the service points at an old binary path or an
/// old cluster directory, which `up` must correct even while it is running.
pub fn service_is_current(cluster_path: impl AsRef<Path>) -> bool {
    let (path, _) = service_paths();
    if !path.exists() {
        return false;
    }
    let Ok(expected) = render_unit(cluster_path) else {
        return false;
    };
    fs::read_to_string(&path).map(|on_disk| on_disk == expected).unwrap_or(false)
}

fn render_unit(cluster_path: impl AsRef<Path>) -> Result<String> {
    let resolved_cluster = fs::canonicalize(cluster_path.as_ref())
        .unwrap_or_else(|_| cluster_path.as_ref().to_path_buf());
    let cluster_dir = resolved_cluster
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_string_lossy()
        .into_owned();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "cuttle".to_string());
    Ok(if cfg!(target_os = "macos") {
        render_launchd_plist(&cluster_dir, &exe)
    } else {
        render_systemd_unit(&cluster_dir, &exe)
    })
}

pub fn uninstall_service() -> Result<i32> {
    uninstall_service_with_ctl(true)
}

#[cfg(test)]
pub(crate) mod master_key_tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::TempDir;

    /// Serialises the HOME / CUTTLE_MASTER_KEY manipulation shared by the
    /// daemon and doctor master-key tests: cargo runs lib tests on parallel
    /// threads and environment variables are process-wide.
    pub(crate) static MASTER_KEY_ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Restores HOME and drops CUTTLE_MASTER_KEY when the test ends. Dropped
    /// before the mutex guard in the returned tuple, so restoration happens
    /// while the lock is still held.
    pub(crate) struct EnvRestore(Option<std::ffi::OsString>);

    impl Drop for EnvRestore {
        fn drop(&mut self) {

                    match self.0.take() {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
            std::env::remove_var("CUTTLE_MASTER_KEY");
        }
    }

    /// Test env held under MASTER_KEY_ENV_LOCK. Field order is load-bearing:
    /// EnvRestore drops while the guard is still held, so a finishing test
    /// can never restore HOME into the middle of the next lock-holder's run
    /// (tuple destructuring could not guarantee this drop order).
    pub(crate) struct LockedEnv {
        _restore: EnvRestore,
        _guard: std::sync::MutexGuard<'static, ()>,
        pub dir: TempDir,
    }

    pub(crate) fn setup_env() -> LockedEnv {
        let guard = MASTER_KEY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let restore = EnvRestore(std::env::var_os("HOME"));
        let dir = TempDir::new().unwrap();
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("CUTTLE_MASTER_KEY");
        LockedEnv { _restore: restore, _guard: guard, dir }
    }

    pub(crate) fn cluster_yaml(dir: &Path, master_key: Option<&str>) -> PathBuf {
        let path = dir.join("cluster.yaml");
        let key_line = match master_key {
            Some(k) => format!("  master_key: {k}\n"),
            None => String::new(),
        };
        fs::write(
            &path,
            format!("version: 2\ngateway:\n  port: 4000\n{key_line}hosts: {{}}\nmodels: {{}}\nrouting: {{}}\n"),
        )
        .unwrap();
        path
    }

    pub(crate) fn write_key_file(dir: &Path, key: &str) {
        let kf = dir.join(".cuttle").join("master.key");
        fs::create_dir_all(kf.parent().unwrap()).unwrap();
        fs::write(&kf, key).unwrap();
    }

    fn litellm_master_key(children: &[Child]) -> Option<String> {
        children
            .iter()
            .find(|c| c.name == "cuttle-litellm")
            .and_then(|c| c.env.get("LITELLM_MASTER_KEY").cloned())
    }

    #[test]
    fn env_key_wins_over_file_and_yaml_for_litellm() {

                let env = setup_env();
        let path = cluster_yaml(env.dir.path(), Some("sk-yaml"));
        write_key_file(env.dir.path(), "sk-file");
        std::env::set_var("CUTTLE_MASTER_KEY", "sk-env");
        let children = default_children(&path, env.dir.path(), 4000, 4001, 4002);
        assert_eq!(litellm_master_key(&children).as_deref(), Some("sk-env"));
    }

    #[test]
    fn key_file_wins_over_yaml_for_litellm() {
        let env = setup_env();
        let path = cluster_yaml(env.dir.path(), Some("sk-yaml"));
        write_key_file(env.dir.path(), "sk-file");
        let children = default_children(&path, env.dir.path(), 4000, 4001, 4002);
        assert_eq!(litellm_master_key(&children).as_deref(), Some("sk-file"));
    }

    #[test]
    fn yaml_key_used_when_no_env_or_file() {
        let env = setup_env();
        let path = cluster_yaml(env.dir.path(), Some("sk-yaml"));
        let children = default_children(&path, env.dir.path(), 4000, 4001, 4002);
        assert_eq!(litellm_master_key(&children).as_deref(), Some("sk-yaml"));
    }

    #[test]
    fn ensure_master_key_writes_file_not_yaml_when_nothing_resolves() {
        let env = setup_env();
        let path = cluster_yaml(env.dir.path(), None);
        let before = fs::read_to_string(&path).unwrap();
        let key = ensure_master_key(&path).unwrap();
        assert!(key.starts_with("sk-cuttle-"));
        let kf = env.dir.path().join(".cuttle").join("master.key");
        assert_eq!(fs::read_to_string(&kf).unwrap(), key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&kf).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "master.key must be owner-only");
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            before,
            "cluster.yaml must not be rewritten"
        );
        assert_eq!(ensure_master_key(&path).unwrap(), key, "second call is idempotent");
    }

    #[test]
    fn ensure_master_key_reuses_resolved_key_without_writing() {
        let env = setup_env();
        let path = cluster_yaml(env.dir.path(), Some("sk-yaml"));
        let before = fs::read_to_string(&path).unwrap();
        assert_eq!(ensure_master_key(&path).unwrap(), "sk-yaml");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert!(!env.dir.path().join(".cuttle").join("master.key").exists());
    }
}

#[cfg(test)]
mod orphan_and_first_run_tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::TempDir;

    /// Serialises HOME / PATH / CUTTLE_RUN_DIR / CUTTLE_NO_AUTO_INSTALL
    /// mutation: these are process-wide and cargo runs lib tests in parallel.
    /// Every env-mutating lib test shares MASTER_KEY_ENV_LOCK — a local
    /// "take both locks" guard was dropped at lock_env() return, which let
    /// orphan tests race the other families for years.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvRestore {
        home: Option<std::ffi::OsString>,
        path: Option<std::ffi::OsString>,
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {

                    match self.home.take() {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
            match self.path.take() {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
            std::env::remove_var("CUTTLE_RUN_DIR");
            std::env::remove_var("CUTTLE_LITELLM_BIN");
            std::env::remove_var("CUTTLE_NO_AUTO_INSTALL");
        }
    }

    /// Both guards, in one value the caller holds for the whole test. Field
    /// order is load-bearing: ENV_LOCK releases first, the cross-module
    /// MASTER_KEY_ENV_LOCK last, so env restoration (EnvRestore drops before
    /// the guards) always happens while both locks are held.
    struct BothEnvLocks {
        _env: std::sync::MutexGuard<'static, ()>,
        _master: std::sync::MutexGuard<'static, ()>,
    }

    fn lock_env() -> BothEnvLocks {
        // Hold the cross-module lock for the CALLER's scope, not this fn's:
        // agent/nodes/router/doctor/master_key tests all mutate HOME/CUTTLE_*
        // under MASTER_KEY_ENV_LOCK, and lib tests run in parallel threads.
        let master = super::master_key_tests::MASTER_KEY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        BothEnvLocks { _env: env, _master: master }
    }

    fn exe() -> String {
        std::env::current_exe().unwrap().to_string_lossy().into_owned()
    }

    // -- issue #96: foreign stack detection -------------------------------

    #[test]
    fn foreign_stack_from_other_cluster_path_is_detected_with_pid_and_site() {
        let dir = TempDir::new().unwrap();
        let our_cluster = dir.path().join("cluster.yaml");
        fs::write(&our_cluster, "version: 2\n").unwrap();
        let other = dir.path().join("other").join("cluster.yaml");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "version: 2\n").unwrap();
        let other_canonical = fs::canonicalize(&other).unwrap();
        let our_child = Child::new(
            "cuttle-controller",
            vec![
                exe(),
                "controller".into(),
                "--site".into(),
                our_cluster.to_string_lossy().into_owned(),
            ],
            8099,
        );
        let candidates = vec![
            // our own child with lost metadata: not foreign (adopt path)
            (111, our_child.argv.clone()),
            // a controller from a different cluster path: foreign
            (
                222,
                vec![
                    exe(),
                    "controller".into(),
                    "--site".into(),
                    other.to_string_lossy().into_owned(),
                ],
            ),
            // unrelated process that happens to carry --site: not a stack
            (333, vec!["nginx".into(), "--site".into(), "/nowhere".into()]),
        ];
        let stacks = classify_foreign_stacks(&our_cluster, &[our_child], candidates);
        assert_eq!(
            stacks,
            vec![ForeignStack {
                pid: 222,
                role: "controller".into(),
                site: other_canonical.to_string_lossy().into_owned(),
            }]
        );
        let msg = foreign_stack_port_error(8099, "cuttle-controller", &stacks[0]);
        assert!(msg.contains("222"), "{msg}");
        assert!(msg.contains("8099"), "{msg}");
        assert!(
            msg.contains(&other_canonical.to_string_lossy().to_string()),
            "{msg}"
        );
    }

    #[test]
    fn same_cluster_path_is_not_foreign_even_when_metadata_is_lost() {
        let dir = TempDir::new().unwrap();
        let our_cluster = dir.path().join("cluster.yaml");
        fs::write(&our_cluster, "version: 2\n").unwrap();
        let candidates = vec![(
            444,
            vec![
                "/some/other/cuttle/build".into(),
                "router".into(),
                "--site".into(),
                fs::canonicalize(&our_cluster).unwrap().to_string_lossy().into_owned(),
                "--litellm".into(),
                "http://127.0.0.1:4001".into(),
            ],
        )];
        assert!(classify_foreign_stacks(&our_cluster, &[], candidates).is_empty());
    }

    #[test]
    fn stale_pidfile_recycled_by_unrelated_process_is_forgotten() {
        let _g = lock_env();
        let _restore = EnvRestore {
            home: std::env::var_os("HOME"),
            path: std::env::var_os("PATH"),
        };
        let dir = TempDir::new().unwrap();
        let run = dir.path().join("run");
        fs::create_dir_all(&run).unwrap();
        
        std::env::set_var("CUTTLE_RUN_DIR", &run);
        // Record names *this test process* with a start time it cannot have:
        // exactly the pid-reuse case from the issue.
        let meta = serde_json::json!({
            "pid": std::process::id(),
            "argv": ["cuttle", "controller", "--site", "/nowhere/cluster.yaml"],
            "started_ts": 0.0,
            "pgid": std::process::id() as i32,
            "start_time": 1,
        });
        fs::write(run.join("cuttle-controller.json"), meta.to_string()).unwrap();
        let children = vec![Child::new(
            "cuttle-controller",
            vec!["cuttle".into(), "controller".into()],
            8099,
        )];
        forget_stale_records(&children);
        assert!(
            !run.join("cuttle-controller.json").exists(),
            "stale record must be dropped"
        );
    }

    // -- issue #58: litellm first-run --------------------------------------

    #[test]
    fn no_auto_install_env_keeps_the_hard_error() {

                let _g = lock_env();
        let _restore = EnvRestore {
            home: std::env::var_os("HOME"),
            path: std::env::var_os("PATH"),
        };
        let dir = TempDir::new().unwrap();
        // PATH without any litellm; HOME without ~/.local/bin/litellm.
        std::env::set_var("HOME", dir.path());
        std::env::set_var("PATH", dir.path());
        std::env::set_var("CUTTLE_NO_AUTO_INSTALL", "1");
        let err = ensure_litellm_installed().unwrap_err().to_string();
        assert!(err.contains(LITELLM_INSTALL_CMD), "{err}");
        assert!(err.contains("CUTTLE_NO_AUTO_INSTALL"), "{err}");
    }

    #[test]
    fn missing_litellm_is_installed_via_stub_uv_and_re_resolved() {

                let _g = lock_env();
        let _restore = EnvRestore {
            home: std::env::var_os("HOME"),
            path: std::env::var_os("PATH"),
        };
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        std::env::set_var("HOME", dir.path());
        std::env::set_var("PATH", &bin);
        std::env::remove_var("CUTTLE_NO_AUTO_INSTALL");
        // litellm is missing right now:
        assert!(!proc::check_binary_exists(&resolve_litellm_bin()));
        // Stub `uv`: writes the litellm binary where the real uv would.
        let uv = bin.join("uv");
        fs::write(
            &uv,
            "#!/bin/sh\n/bin/mkdir -p \"$HOME/.local/bin\"\nprintf '#!/bin/sh\\nexit 0\\n' > \"$HOME/.local/bin/litellm\"\n/bin/chmod +x \"$HOME/.local/bin/litellm\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&uv, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let ran = ensure_litellm_installed().unwrap();
        assert_eq!(ran.as_deref(), Some(LITELLM_INSTALL_CMD));
        assert!(proc::check_binary_exists(&resolve_litellm_bin()));
        assert!(dir.path().join(".local/bin/litellm").exists());
    }

    #[test]
    fn disabled_auto_install_errors_even_with_uv_on_path() {

                let _g = lock_env();
        let _restore = EnvRestore {
            home: std::env::var_os("HOME"),
            path: std::env::var_os("PATH"),
        };
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        std::env::set_var("HOME", dir.path());
        std::env::set_var("PATH", &bin);
        // `uv` on PATH but no litellm installed and auto-install disabled:
        // still an error, no install attempted.
        fs::write(bin.join("uv"), "#!/bin/sh\necho should-not-run\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(bin.join("uv"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("CUTTLE_NO_AUTO_INSTALL", "1");
        assert!(ensure_litellm_installed().is_err());
        assert!(!dir.path().join(".local/bin/litellm").exists());
    }
}

#[cfg(test)]
mod windows_support_tests {
    use super::*;

    #[test]
    fn service_backend_keeps_unix_supervisors_and_refuses_windows() {
        assert_eq!(service_backend_decision("macos"), ServiceBackend::LaunchdAgent);
        assert_eq!(service_backend_decision("linux"), ServiceBackend::SystemdUserUnit);
        // Non-mac, non-Windows keeps the pre-existing systemd path unchanged.
        assert_eq!(service_backend_decision("freebsd"), ServiceBackend::SystemdUserUnit);
        assert_eq!(service_backend_decision("windows"), ServiceBackend::Unsupported);
    }

    #[test]
    fn untracked_port_is_unverifiable_only_when_held_and_unanswerable() {
        // Windows shape: port held, no owner, no listener-identity capability.
        assert_eq!(
            untracked_port_state(true, None, false),
            UntrackedPortState::Unverifiable
        );
        // Owner identified: normal logic applies.
        assert_eq!(
            untracked_port_state(true, Some(42), false),
            UntrackedPortState::Answerable
        );
        // Port free: nothing to verify.
        assert_eq!(
            untracked_port_state(false, None, false),
            UntrackedPortState::Answerable
        );
        // OS can answer, found nobody: pre-existing (racy) behaviour.
        assert_eq!(
            untracked_port_state(true, None, true),
            UntrackedPortState::Answerable
        );
    }
}
