use anyhow::{anyhow, Result};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

use crate::daemon::{port_in_use, shutdown_signal};
use crate::probe::{
    detect_backends_excluding, detect_chip, detect_memory_gb, detect_models, detect_os,
};
use crate::proc;

pub const AGENT_PORT: u16 = 8100;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined_at: Option<String>,
}

/// The address a coordinator should dial back to reach this node.
/// Enrollment used to advertise loopback, so a remote join always failed.
pub fn advertise_url_from(ip: Option<std::net::IpAddr>, port: u16) -> String {
    match ip {
        Some(ip) => format!("http://{ip}:{port}"),
        None => format!("http://127.0.0.1:{port}"),
    }
}

pub fn advertise_url(port: u16) -> String {
    advertise_url_from(detect_local_ip(), port)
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

pub fn save_node_enrollment(enrollment: &NodeEnrollment) -> Result<()> {
    let p = node_state_path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
        set_mode(parent, 0o700);
    }
    fs::write(&p, serde_json::to_string_pretty(enrollment)?)?;
    set_mode(&p, 0o600);
    Ok(())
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
        "memory_gb": detect_memory_gb(),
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

pub async fn join(
    coordinator_url: &str,
    token: &str,
    name: &str,
    port: u16,
) -> Result<(u16, Value)> {
    let advertise = advertise_url(port);
    let fp = default_fingerprint_excluding(&[port]).await;
    let body = json!({
        "token": token,
        "agent_token": token,
        "name": name,
        "advertise_url": advertise,
        "entry": {
            "os": detect_os(),
            "memory_gb": detect_memory_gb(),
            "labels": {},
            "backend": {},
        },
        "fingerprint": fp,
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()?;
    let trimmed_coord = coordinator_url.trim_end_matches('/');
    let url = format!("{trimmed_coord}/node/join");
    let resp = client.post(url).json(&body).send().await?;
    let status = resp.status().as_u16();
    let payload = resp
        .json::<Value>()
        .await
        .unwrap_or_else(|_| json!({ "error": "invalid coordinator response" }));
    if status == 200 {
        let node_name = payload
            .get("node")
            .and_then(|v| v.as_str())
            .unwrap_or(name)
            .to_string();
        let enrollment = NodeEnrollment {
            coordinator_url: trimmed_coord.to_string(),
            node_name,
            agent_token: token.to_string(),
            agent_host: default_agent_host(),
            agent_port: port,
            advertise_url: Some(advertise),
            discovery_method: Some("explicit".to_string()),
            joined_at: Some(chrono::Utc::now().to_rfc3339()),
        };
        save_node_enrollment(&enrollment)?;
    }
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
            eprintln!(
                "warning: launchctl bootstrap: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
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
    let _ = Command::new("systemctl")
        .args(["--user", "enable", "--now", AGENT_SYSTEMD_UNIT])
        .output();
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
    use super::advertise_url_from;

    #[test]
    fn advertise_prefers_a_routable_ip_and_falls_back_to_loopback() {
        let lan: std::net::IpAddr = "10.0.0.50".parse().unwrap();
        assert_eq!(advertise_url_from(Some(lan), 8100), "http://10.0.0.50:8100");
        assert_eq!(advertise_url_from(None, 8100), "http://127.0.0.1:8100");
    }
}
