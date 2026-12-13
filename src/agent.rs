use anyhow::{anyhow, Result};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::daemon::{port_in_use, shutdown_signal};
use crate::errors::CuttleError;
use crate::probe::{
    detect_backends_excluding, detect_chip, detect_memory_gb, detect_models, detect_os,
};
use crate::proc;

pub const AGENT_PORT: u16 = 8100;
pub const DEFAULT_AGENT_HOST: &str = "0.0.0.0";
pub const AGENT_HOST: &str = "0.0.0.0";
pub const AGENT_SERVICE_ID: &str = "com.cuttle.agent";
pub const AGENT_SYSTEMD_UNIT: &str = "cuttle-agent.service";

fn default_agent_host() -> String {
    AGENT_HOST.to_string()
}

fn default_agent_port() -> u16 {
    AGENT_PORT
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeEnrollment {
    pub coordinator_url: String,
    pub node_name: String,
    pub agent_token: String,
    #[serde(default = "default_agent_host")]
    pub agent_host: String,
    #[serde(default = "default_agent_port")]
    pub agent_port: u16,
    #[serde(default)]
    pub advertise_url: Option<String>,
    #[serde(default)]
    pub discovery_method: Option<String>,
    #[serde(default)]
    pub joined_at: Option<String>,
}

pub fn generate_agent_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("cuttle-agent-{}", URL_SAFE_NO_PAD.encode(bytes))
}

pub fn default_node_name() -> String {
    let raw = sysinfo::System::host_name().unwrap_or_default();
    let short = raw.split('.').next().unwrap_or("").trim();
    let sanitized: String = short
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "node".to_string()
    } else {
        trimmed
    }
}

/// The address a coordinator should dial back to reach this node.
/// Enrollment used to advertise loopback, so a remote join always failed.
pub fn advertise_url_from(ip: Option<IpAddr>, port: u16) -> String {
    match ip {
        Some(IpAddr::V4(v4)) => format!("http://{v4}:{port}"),
        Some(IpAddr::V6(v6)) => format!("http://[{v6}]:{port}"),
        None => format!("http://127.0.0.1:{port}"),
    }
}

pub fn advertise_url(port: u16) -> String {
    advertise_url_from(detect_local_ip(), port)
}

/// Choose the local egress IP that routes to `coordinator_url` so LAN joins advertise
/// our LAN IP and Tailscale joins advertise our Tailscale IP.
pub fn advertise_url_for_coordinator(coordinator_url: &str, port: u16) -> String {
    if let Some(ip) = detect_egress_ip_for_url(coordinator_url) {
        return advertise_url_from(Some(ip), port);
    }
    advertise_url(port)
}

fn parse_url_host_port(url: &str) -> Option<(String, u16)> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let authority = rest.split('/').next()?;
    if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(8099);
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse::<u16>().unwrap_or(8099))),
        None => Some((authority.to_string(), 8099)),
    }
}

fn detect_egress_ip_for_url(coordinator_url: &str) -> Option<IpAddr> {
    let (host, port) = parse_url_host_port(coordinator_url)?;
    let target_ip: IpAddr = host.parse().ok()?;
    if target_ip.is_loopback() {
        return Some(target_ip);
    }
    let bind = if target_ip.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind).ok()?;
    sock.connect(SocketAddr::new(target_ip, port.max(1))).ok()?;
    sock.local_addr().ok().map(|a| a.ip())
}

fn detect_local_ip() -> Option<std::net::IpAddr> {
    if let Ok(out) = std::process::Command::new("tailscale")
        .args(["ip", "-4"])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(ip) = text
                .lines()
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse().ok())
            {
                return Some(ip);
            }
        }
    }
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("10.255.255.255:1").ok()?;
    sock.local_addr().ok().map(|a| a.ip())
}

pub type FingerprintFn = Arc<dyn Fn() -> Value + Send + Sync>;

pub fn slice_path() -> PathBuf {
    proc::home_dir()
        .join(".cuttle")
        .join("agent")
        .join("slice.json")
}

pub fn node_state_path() -> PathBuf {
    proc::home_dir()
        .join(".cuttle")
        .join("agent")
        .join("node.json")
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

pub fn load_node_enrollment() -> Option<NodeEnrollment> {
    let text = fs::read_to_string(node_state_path()).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_node_enrollment(enrollment: &NodeEnrollment) -> Result<(), CuttleError> {
    let p = node_state_path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| enrollment_write_failed(&p, e))?;
        set_mode(parent, 0o700);
    }
    let text =
        serde_json::to_string_pretty(enrollment).map_err(|e| enrollment_write_failed(&p, e))?;
    fs::write(&p, text).map_err(|e| enrollment_write_failed(&p, e))?;
    set_mode(&p, 0o600);
    Ok(())
}

/// Enrollment state write failed during `cuttle join` / agent service install.
/// The coordinator already accepted the join, so this surfaces as `join_failed`
/// with the path that could not be written.
fn enrollment_write_failed(path: &Path, cause: impl std::fmt::Display) -> CuttleError {
    CuttleError::new(
        "join_failed",
        format!(
            "enrollment state could not be written to {}: {cause}",
            path.display()
        ),
        "check that ~/.cuttle is writable, then rerun `cuttle join`",
    )
}

pub fn load_slice() -> Value {
    fs::read_to_string(slice_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}))
}

pub fn save_slice(slice: &Value) -> Result<()> {
    let p = slice_path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(p, serde_json::to_string_pretty(slice)?)?;
    Ok(())
}

/// Loads node enrollment for remote status queries (`node.json`, with a
/// defensive fallback to `slice.json` if it carries `coordinator_url`).
pub fn load_enrollment_for_status() -> Option<NodeEnrollment> {
    if let Some(enrollment) = load_node_enrollment() {
        return Some(enrollment);
    }
    let slice = load_slice();
    let coord = slice
        .get("coordinator_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let node_name = slice
        .get("node")
        .or_else(|| slice.get("node_name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(crate::status::short_hostname);
    let agent_token = slice
        .get("agent_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let agent_port = slice
        .get("agent_port")
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(AGENT_PORT);
    Some(NodeEnrollment {
        coordinator_url: coord.to_string(),
        node_name,
        agent_token,
        agent_host: default_agent_host(),
        agent_port,
        advertise_url: None,
        discovery_method: None,
        joined_at: None,
    })
}

fn agent_memory_gb() -> f64 {
    let probed = detect_memory_gb();
    if probed > 0.0 {
        return probed;
    }
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let total = sys.total_memory();
    if total > 0 {
        return (((total as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0).max(1.0);
    }
    16.0
}

pub async fn default_fingerprint_excluding(exclude_ports: &[u16]) -> Value {
    let backends_vec = detect_backends_excluding(exclude_ports).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .ok();
    let mut backends_map = Map::new();
    let mut models_map = Map::new();
    for (name, url) in backends_vec {
        if let Some(ref c) = client {
            let items = detect_models(c, &name, &url).await;
            models_map.insert(name.clone(), json!(items));
        }
        backends_map.insert(name, json!(url));
    }
    json!({
        "os": detect_os(),
        "chip": detect_chip(),
        "memory_gb": agent_memory_gb(),
        "backends": Value::Object(backends_map),
        "models": Value::Object(models_map),
    })
}

pub async fn default_fingerprint() -> Value {
    default_fingerprint_excluding(&[]).await
}

#[derive(Clone)]
struct AgentState {
    token: String,
    fingerprint: Option<FingerprintFn>,
    listen_port: Option<u16>,
}

async fn token_gate(
    State(st): State<AgentState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    if matches!(req.uri().path(), "/healthz" | "/vitals") {
        return next.run(req).await;
    }
    let header = req
        .headers()
        .get("X-Cuttle-Token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if header != st.token {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response();
    }
    next.run(req).await
}

async fn handle_healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok", "role": "agent" })))
}

async fn handle_vitals() -> impl IntoResponse {
    let v = tokio::task::spawn_blocking(|| crate::vitals::collect_local_vitals("self", None, None))
        .await
        .unwrap_or_default();
    (StatusCode::OK, Json(v))
}

async fn handle_fingerprint(State(st): State<AgentState>) -> impl IntoResponse {
    let fp = match &st.fingerprint {
        Some(f) => f(),
        None => {
            let exclude: Vec<u16> = st.listen_port.into_iter().collect();
            default_fingerprint_excluding(&exclude).await
        }
    };
    (StatusCode::OK, Json(fp))
}

async fn handle_get_slice() -> impl IntoResponse {
    let data = load_slice();
    let empty = data.as_object().is_some_and(|o| o.is_empty());
    if empty {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no slice — join first" })),
        );
    }
    (StatusCode::OK, Json(data))
}

async fn handle_put_slice(_headers: HeaderMap, Json(body): Json<Value>) -> impl IntoResponse {
    match save_slice(&body) {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

async fn handle_status() -> impl IntoResponse {
    let Some(enrollment) = load_enrollment_for_status() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "node is not enrolled with a coordinator — join first" })),
        );
    };
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
        }
    };
    match crate::status::fetch_coordinator_status(
        &client,
        &enrollment.coordinator_url,
        &enrollment.node_name,
        "agent",
    )
    .await
    {
        Ok(snap) => (
            StatusCode::OK,
            Json(serde_json::to_value(snap).unwrap_or_else(|_| json!({}))),
        ),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": err.detail,
                "coordinator_url": err.coordinator_url,
                "queried_from": err.queried_from,
                "hint": "run `cuttle netcheck` to diagnose connectivity",
            })),
        ),
    }
}

pub fn make_agent_app_with_port(
    token: impl Into<String>,
    fingerprint: Option<FingerprintFn>,
    listen_port: Option<u16>,
) -> Router {
    let state = AgentState {
        token: token.into(),
        fingerprint,
        listen_port,
    };
    Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/vitals", get(handle_vitals))
        .route("/fingerprint", get(handle_fingerprint))
        .route("/probe", get(handle_fingerprint).post(handle_fingerprint))
        .route("/slice", get(handle_get_slice).post(handle_put_slice))
        .route("/status", get(handle_status))
        .layer(middleware::from_fn_with_state(state.clone(), token_gate))
        .with_state(state)
}

pub fn make_agent_app(token: impl Into<String>, fingerprint: Option<FingerprintFn>) -> Router {
    make_agent_app_with_port(token, fingerprint, None)
}

/// Resolve the agent's token, bind host, and port from explicit CLI overrides,
/// environment (`CUTTLE_AGENT_TOKEN`), or `~/.cuttle/agent/node.json`.
pub fn resolve_agent_run_config(
    token: Option<&str>,
    host: Option<&str>,
    port: Option<u16>,
) -> Result<(String, String, u16)> {
    let saved = load_node_enrollment();
    let env_token = std::env::var("CUTTLE_AGENT_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let resolved_token = token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or(env_token)
        .or_else(|| {
            saved
                .as_ref()
                .map(|e| e.agent_token.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| {
            anyhow!(
                "no agent token configured — join a cluster first or pass --token"
            )
        })?;

    let resolved_host = host
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            saved
                .as_ref()
                .map(|e| e.agent_host.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(default_agent_host);

    let resolved_port = port
        .or_else(|| saved.as_ref().map(|e| e.agent_port))
        .unwrap_or(AGENT_PORT);

    Ok((resolved_token, resolved_host, resolved_port))
}

pub async fn run_agent(token: &str, host: &str, port: u16) -> Result<()> {
    let app = make_agent_app_with_port(token, None, Some(port));
    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    println!("cuttle agent on {host}:{port} — token-gated, slice from ~/.cuttle/agent/slice.json");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

pub struct DialbackServerGuard {
    shutdown: Option<oneshot::Sender<()>>,
}

impl Drop for DialbackServerGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// Ensure an agent HTTP server is listening on `host:port` so the coordinator's
/// dial-back (`GET /healthz`) succeeds during `cuttle join`. If an agent is already
/// answering on `127.0.0.1:port/healthz`, returns `Ok(None)`.
pub async fn ensure_dialback_listener(
    host: &str,
    port: u16,
    agent_token: &str,
) -> Result<Option<DialbackServerGuard>> {
    if let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(500))
        .build()
    {
        let health = format!("http://127.0.0.1:{port}/healthz");
        if let Ok(resp) = client.get(&health).send().await {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    if v.get("role").and_then(|r| r.as_str()) == Some("agent") {
                        return Ok(None);
                    }
                }
            }
        }
    }

    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    let app = make_agent_app(agent_token, None);
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    Ok(Some(DialbackServerGuard { shutdown: Some(tx) }))
}

pub async fn join_with_agent_token(
    coordinator_url: &str,
    token: &str,
    name: &str,
    port: u16,
    agent_token: Option<&str>,
) -> Result<(u16, Value, String), CuttleError> {
    let advertise = advertise_url_for_coordinator(coordinator_url, port);
    let fp = default_fingerprint_excluding(&[port]).await;
    let mut body = json!({
        "token": token,
        "name": name,
        "advertise_url": advertise,
        "entry": {
            "os": detect_os(),
            "memory_gb": agent_memory_gb(),
            "labels": {},
            "backend": {},
        },
        "fingerprint": fp,
    });
    if let Some(at) = agent_token {
        body["agent_token"] = json!(at);
    }
    let trimmed_coord = coordinator_url.trim_end_matches('/');
    let url = format!("{trimmed_coord}/node/join");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| coordinator_unreachable(&url, e))?;
    let resp = client.post(&url).json(&body).send().await.map_err(|e| {
        coordinator_unreachable(&url, e)
    })?;
    let status = resp.status().as_u16();
    let payload = resp
        .json::<Value>()
        .await
        .unwrap_or_else(|_| json!({ "error": "invalid coordinator response" }));
    Ok((status, payload, advertise))
}

/// Transport failure talking to the coordinator during join — wrong URL,
/// controller down, or firewall. Kept pure (cause as `Display`) so the
/// mapping is testable without a network.
fn coordinator_unreachable(target: &str, cause: impl std::fmt::Display) -> CuttleError {
    CuttleError::new(
        "controller_unreachable",
        format!("could not reach coordinator at {target}: {cause}"),
        "check the coordinator URL and that the controller is running, then rerun `cuttle join`",
    )
}

pub async fn join(
    coordinator_url: &str,
    token: &str,
    name: &str,
    port: u16,
) -> Result<(u16, Value)> {
    let (status, payload, _) =
        join_with_agent_token(coordinator_url, token, name, port, None).await?;
    Ok((status, payload))
}

pub fn agent_service_paths() -> (PathBuf, PathBuf) {
    let home = proc::home_dir();
    let logs = home.join(".cuttle").join("logs");
    if cfg!(target_os = "macos") {
        (
            home.join("Library")
                .join("LaunchAgents")
                .join(format!("{AGENT_SERVICE_ID}.plist")),
            logs,
        )
    } else {
        (
            home.join(".config")
                .join("systemd")
                .join("user")
                .join(AGENT_SYSTEMD_UNIT),
            logs,
        )
    }
}

pub fn render_agent_launchd_plist(exe: &str, home: &Path, logs: &Path) -> String {
    let logs_resolved = fs::canonicalize(logs).unwrap_or_else(|_| logs.to_path_buf());
    let logs_str = logs_resolved.to_string_lossy();
    let path_env = format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        home.display()
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{AGENT_SERVICE_ID}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>agent</string>
        <string>run</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key><string>{path_env}</string>
    </dict>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>StandardOutPath</key><string>{logs_str}/cuttle-agent.out</string>
    <key>StandardErrorPath</key><string>{logs_str}/cuttle-agent.err</string>
</dict>
</plist>
"#
    )
}

pub fn render_agent_systemd_unit(exe: &str) -> String {
    format!(
        r#"[Unit]
Description=cuttle node agent (engine probe and vitals)
After=network-online.target

[Service]
Type=simple
ExecStart={exe} agent run
Restart=always
RestartSec=10
KillSignal=SIGTERM

[Install]
WantedBy=default.target
"#
    )
}

fn render_agent_unit(exe: &str) -> String {
    let home = proc::home_dir();
    let logs = home.join(".cuttle").join("logs");
    if cfg!(target_os = "macos") {
        render_agent_launchd_plist(exe, &home, &logs)
    } else {
        render_agent_systemd_unit(exe)
    }
}

/// Install or update the user service (`launchd` on macOS, `systemd --user` on
/// Linux) for `cuttle agent run`. The token is persisted in mode-0600
/// `~/.cuttle/agent/node.json` and is never written into the unit/plist file.
pub fn install_agent_service_with_ctl(
    token: Option<&str>,
    host: Option<&str>,
    port: Option<u16>,
    run_ctl: bool,
) -> Result<i32> {
    let (resolved_token, resolved_host, resolved_port) =
        resolve_agent_run_config(token, host, port)?;

    let mut enrollment = load_node_enrollment().unwrap_or_else(|| NodeEnrollment {
        coordinator_url: String::new(),
        node_name: String::new(),
        agent_token: resolved_token.clone(),
        agent_host: resolved_host.clone(),
        agent_port: resolved_port,
        advertise_url: None,
        discovery_method: None,
        joined_at: None,
    });
    enrollment.agent_token = resolved_token;
    enrollment.agent_host = resolved_host.clone();
    enrollment.agent_port = resolved_port;
    save_node_enrollment(&enrollment)?;

    let (path, logs) = agent_service_paths();
    fs::create_dir_all(&logs)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "cuttle".to_string());
    let content = render_agent_unit(&exe);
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
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(anyhow!(
                "launchctl bootstrap failed: {detail}\n\
                 log in on the console for this user (a GUI session is required for the launchd agent), \
                 then rerun `cuttle agent service install`, or run `cuttle agent run` in the foreground"
            ));
        }
        let _ = Command::new("launchctl")
            .args(["kickstart", &format!("gui/{uid}/{AGENT_SERVICE_ID}")])
            .output();
        println!(
            "cuttle-agent installed as launchd agent: {} ({})",
            path.display(),
            if existed { "updated" } else { "created" }
        );
        println!(
            "listening on {resolved_host}:{resolved_port}; starts at login; logs in ~/.cuttle/logs/"
        );
        return Ok(0);
    }

    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();
    let out = Command::new("systemctl")
        .args(["--user", "enable", "--now", AGENT_SYSTEMD_UNIT])
        .output()?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(anyhow!(
            "systemctl --user enable --now {AGENT_SYSTEMD_UNIT} failed: {detail}\n\
             if this is a headless session, run `loginctl enable-linger $USER` and retry, \
             or run `cuttle agent run` in the foreground"
        ));
    }
    println!(
        "cuttle-agent installed as systemd user unit: {} ({})",
        path.display(),
        if existed { "updated" } else { "created" }
    );
    println!("listening on {resolved_host}:{resolved_port}; starts at login");
    Ok(0)
}

pub fn install_agent_service(
    token: Option<&str>,
    host: Option<&str>,
    port: Option<u16>,
) -> Result<i32> {
    install_agent_service_with_ctl(token, host, port, true)
}

pub fn uninstall_agent_service_with_ctl(run_ctl: bool) -> Result<i32> {
    let (path, _logs) = agent_service_paths();
    if !path.exists() {
        println!("no cuttle-agent service installed");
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
                .args(["--user", "disable", "--now", AGENT_SYSTEMD_UNIT])
                .output();
        }
    }
    fs::remove_file(&path)?;
    println!("cuttle-agent service removed");
    Ok(0)
}

pub fn uninstall_agent_service() -> Result<i32> {
    uninstall_agent_service_with_ctl(true)
}

pub fn agent_service_loaded() -> bool {
    if cfg!(target_os = "macos") {
        #[cfg(unix)]
        let uid = nix::unistd::getuid().as_raw();
        #[cfg(not(unix))]
        let uid = 0u32;
        return Command::new("launchctl")
            .args(["print", &format!("gui/{uid}/{AGENT_SERVICE_ID}")])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    }
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", AGENT_SYSTEMD_UNIT])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentServiceStatus {
    pub installed: bool,
    pub loaded: bool,
    pub reachable: bool,
    pub unit_path: String,
    pub host: String,
    pub port: u16,
    pub token_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinator_url: Option<String>,
}

pub fn agent_service_status(check_supervisor: bool) -> AgentServiceStatus {
    let (path, _) = agent_service_paths();
    let installed = path.exists();
    let loaded = if check_supervisor {
        agent_service_loaded()
    } else {
        false
    };
    let saved = load_node_enrollment();
    let host = saved
        .as_ref()
        .map(|e| e.agent_host.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(default_agent_host);
    let port = saved.as_ref().map(|e| e.agent_port).unwrap_or(AGENT_PORT);
    let token_configured = saved
        .as_ref()
        .is_some_and(|e| !e.agent_token.trim().is_empty());
    let node_name = saved
        .as_ref()
        .map(|e| e.node_name.clone())
        .filter(|s| !s.is_empty());
    let coordinator_url = saved
        .as_ref()
        .map(|e| e.coordinator_url.clone())
        .filter(|s| !s.is_empty());
    let reachable = port_in_use(port);

    AgentServiceStatus {
        installed,
        loaded,
        reachable,
        unit_path: path.to_string_lossy().into_owned(),
        host,
        port,
        token_configured,
        node_name,
        coordinator_url,
    }
}

#[cfg(test)]
mod tests {
    use super::{advertise_url_from, coordinator_unreachable, enrollment_write_failed};

    #[test]
    fn advertise_prefers_a_routable_ip_and_falls_back_to_loopback() {
        let lan: std::net::IpAddr = "10.0.0.50".parse().unwrap();
        assert_eq!(advertise_url_from(Some(lan), 8100), "http://10.0.0.50:8100");
        assert_eq!(advertise_url_from(None, 8100), "http://127.0.0.1:8100");
    }

    #[test]
    fn transport_failure_maps_to_controller_unreachable_with_a_fix() {
        let cause = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "connection refused");
        let err = coordinator_unreachable("http://10.0.0.9:8110/node/join", &cause);
        assert_eq!(err.kind, "controller_unreachable");
        assert!(
            err.cause
                .contains("http://10.0.0.9:8110/node/join")
                && err.cause.contains("connection refused"),
            "{}",
            err.cause
        );
        let text = err.render_human();
        assert!(text.starts_with("controller_unreachable:"), "{text}");
        assert!(text.contains("\nfix: "), "{text}");
    }

    #[test]
    fn enrollment_write_failure_maps_to_join_failed_naming_the_path() {
        let cause = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        );
        let err = enrollment_write_failed(std::path::Path::new("/home/u/.cuttle/agent/node.json"), &cause);
        assert_eq!(err.kind, "join_failed");
        assert!(err.cause.contains("node.json"), "{}", err.cause);
        assert!(err.cause.contains("permission denied"), "{}", err.cause);
        assert!(err.fix.is_some());
    }
}
