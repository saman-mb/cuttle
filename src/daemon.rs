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

    pub fn start_children(&self, wait_s: f64) -> StartResult {
        for child in &self.children {
            let bin = &child.argv[0];
            if !proc::check_binary_exists(bin) {
                return StartResult {
                    started: vec![],
                    adopted: vec![],
                    unhealthy: vec![],
                    error: Some(format!(
                        "{bin} is not installed — {} cannot start. Install native litellm: uv tool install 'litellm[proxy]'",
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
            if proc::recorded_pid(&child.name).is_some() {
                // The record survived but the process it names did not (reboot,
                // crash, pid reuse). Drop it before spawning so nothing can
                // adopt the stale number.
                proc::forget(&child.name);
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
                    let who = owner
                        .map(|pid| format!("pid {pid}"))
                        .unwrap_or_else(|| "an unidentified process".to_string());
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
            } else {
                not_running.push(child.name.clone());
            }
        }
        StopResult {
            stopped,
            not_running,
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

pub fn service_paths() -> (PathBuf, PathBuf) {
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

    pub(crate) fn setup_env() -> (EnvRestore, std::sync::MutexGuard<'static, ()>, TempDir) {
        let g = MASTER_KEY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let restore = EnvRestore(std::env::var_os("HOME"));
        let dir = TempDir::new().unwrap();
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("CUTTLE_MASTER_KEY");
        (restore, g, dir)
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
        let (_r, _g, dir) = setup_env();
        let path = cluster_yaml(dir.path(), Some("sk-yaml"));
        write_key_file(dir.path(), "sk-file");
        std::env::set_var("CUTTLE_MASTER_KEY", "sk-env");
        let children = default_children(&path, dir.path(), 4000, 4001, 4002);
        assert_eq!(litellm_master_key(&children).as_deref(), Some("sk-env"));
    }

    #[test]
    fn key_file_wins_over_yaml_for_litellm() {
        let (_r, _g, dir) = setup_env();
        let path = cluster_yaml(dir.path(), Some("sk-yaml"));
        write_key_file(dir.path(), "sk-file");
        let children = default_children(&path, dir.path(), 4000, 4001, 4002);
        assert_eq!(litellm_master_key(&children).as_deref(), Some("sk-file"));
    }

    #[test]
    fn yaml_key_used_when_no_env_or_file() {
        let (_r, _g, dir) = setup_env();
        let path = cluster_yaml(dir.path(), Some("sk-yaml"));
        let children = default_children(&path, dir.path(), 4000, 4001, 4002);
        assert_eq!(litellm_master_key(&children).as_deref(), Some("sk-yaml"));
    }

    #[test]
    fn ensure_master_key_writes_file_not_yaml_when_nothing_resolves() {
        let (_r, _g, dir) = setup_env();
        let path = cluster_yaml(dir.path(), None);
        let before = fs::read_to_string(&path).unwrap();
        let key = ensure_master_key(&path).unwrap();
        assert!(key.starts_with("sk-cuttle-"));
        let kf = dir.path().join(".cuttle").join("master.key");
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
        let (_r, _g, dir) = setup_env();
        let path = cluster_yaml(dir.path(), Some("sk-yaml"));
        let before = fs::read_to_string(&path).unwrap();
        assert_eq!(ensure_master_key(&path).unwrap(), "sk-yaml");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert!(!dir.path().join(".cuttle").join("master.key").exists());
    }
}
