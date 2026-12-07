use anyhow::Result;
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
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

use crate::daemon::shutdown_signal;
use crate::probe::{detect_backends, detect_chip, detect_memory_gb, detect_os};
use crate::proc;

pub const AGENT_PORT: u16 = 8100;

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

fn default_agent_host() -> String {
    "0.0.0.0".to_string()
}

fn default_agent_port() -> u16 {
    AGENT_PORT
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeEnrollment {
    pub coordinator_url: String,
    pub node_name: String,
    #[serde(default)]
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

pub fn node_state_path() -> PathBuf {
    proc::home_dir()
        .join(".cuttle")
        .join("agent")
        .join("node.json")
}

pub fn load_node_enrollment() -> Option<NodeEnrollment> {
    let text = fs::read_to_string(node_state_path()).ok()?;
    let enrollment: NodeEnrollment = serde_json::from_str(&text).ok()?;
    if enrollment.coordinator_url.trim().is_empty() {
        return None;
    }
    Some(enrollment)
}

pub fn save_node_enrollment(enrollment: &NodeEnrollment) -> Result<()> {
    let p = node_state_path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&p, serde_json::to_string_pretty(enrollment)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
    }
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

pub async fn default_fingerprint() -> Value {
    let backends_vec = detect_backends(None).await;
    let mut backends_map = Map::new();
    for (name, url) in backends_vec {
        backends_map.insert(name, json!(url));
    }
    json!({
        "os": detect_os(),
        "chip": detect_chip(),
        "memory_gb": detect_memory_gb(),
        "backends": Value::Object(backends_map),
    })
}

#[derive(Clone)]
struct AgentState {
    token: String,
    fingerprint: Option<FingerprintFn>,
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
        None => default_fingerprint().await,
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

pub fn make_agent_app(token: impl Into<String>, fingerprint: Option<FingerprintFn>) -> Router {
    let state = AgentState {
        token: token.into(),
        fingerprint,
    };
    Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/vitals", get(handle_vitals))
        .route("/fingerprint", get(handle_fingerprint))
        .route("/slice", get(handle_get_slice).post(handle_put_slice))
        .route("/status", get(handle_status))
        .layer(middleware::from_fn_with_state(state.clone(), token_gate))
        .with_state(state)
}

pub async fn run_agent(token: &str, host: &str, port: u16) -> Result<()> {
    let app = make_agent_app(token, None);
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
    let fp = default_fingerprint().await;
    let body = json!({
        "token": token,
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
    let url = format!("{}/node/join", coordinator_url.trim_end_matches('/'));
    let resp = client.post(url).json(&body).send().await?;
    let status = resp.status().as_u16();
    let payload = resp
        .json::<Value>()
        .await
        .unwrap_or_else(|_| json!({ "error": "invalid coordinator response" }));
    Ok((status, payload))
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
