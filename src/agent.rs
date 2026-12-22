use anyhow::{anyhow, Result};
use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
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
use crate::upgrade;
use crate::probe::{
    detect_backends_excluding, detect_chip, detect_memory_gb, detect_models, detect_os,
};
use crate::proc;

mod delivery;
pub use delivery::pull_worker_model;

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
    let mut fingerprint = json!({
        "os": detect_os(),
        "chip": detect_chip(),
        "memory_gb": agent_memory_gb(),
        // #104: doctor version-drift rows read this; workers older than this
        // field report no version and doctor degrades to "unverifiable".
        "version": upgrade::VERSION,
        "target": upgrade::target_triple(),
        "backends": Value::Object(backends_map),
        "models": Value::Object(models_map),
    });
    crate::fit::enrich_local_hardware(&mut fingerprint);
    fingerprint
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

/// Issue #60 data-plane proxy target resolution. Closed set: only the slice's
/// own node and its `backends` entries resolve, so the route can never be
/// turned into an open relay. An entry's `gateway_url` wins (it is the
/// OpenAI-compatible data plane and what the cluster schema requires);
/// `control_url` is the fallback; a bare string entry is used as-is.
/// Only http(s) URLs resolve — anything else 404s like an unknown pair.
fn resolve_proxy_target(slice: &Value, host: &str, backend: &str) -> Option<String> {
    if slice.get("node").and_then(Value::as_str)? != host {
        return None;
    }
    let entry = slice.get("backends")?.get(backend)?;
    let url = match entry.as_str() {
        Some(s) => s,
        None => entry
            .get("gateway_url")
            .or_else(|| entry.get("control_url"))
            .and_then(Value::as_str)?,
    };
    let trimmed = url.trim_end_matches('/');
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return None;
    }
    Some(trimmed.to_string())
}

/// Forwards `GET|POST|... /proxy/<host>/<backend>/<tail>` to the matching
/// engine on this worker. Engines bound to the worker's loopback are
/// unreachable by direct URL, so the coordinator dials the enrolled agent at
/// `http://<worker>:8100/proxy/<host>/<backend>/<tail>` instead (issue #60).
/// Unknown pairs 404; the token gate covers this route like every route
/// except /healthz and /vitals.
async fn handle_proxy(
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown host/backend — the proxy only resolves this node's slice backends" })),
        )
            .into_response()
    };
    let rest = uri.path().strip_prefix("/proxy/").unwrap_or("");
    let mut parts = rest.splitn(3, '/');
    let host = parts.next().unwrap_or("");
    let backend = parts.next().unwrap_or("");
    let tail = parts.next().unwrap_or("");
    if host.is_empty() || backend.is_empty() {
        return not_found();
    }
    let Some(base) = resolve_proxy_target(&load_slice(), host, backend) else {
        return not_found();
    };
    let mut target = if tail.is_empty() {
        base
    } else {
        format!("{base}/{tail}")
    };
    if let Some(q) = uri.query() {
        target.push('?');
        target.push_str(q);
    }
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response()
        }
    };
    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .unwrap_or(reqwest::Method::GET);
    let mut req = client.request(req_method, &target);
    // Forward content-type only: relaying arbitrary coordinator headers would
    // leak the X-Cuttle-Token to local engines.
    if let Some(ct) = headers.get("content-type") {
        req = req.header("content-type", ct);
    }
    if !body.is_empty() {
        req = req.body(body.to_vec());
    }
    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("engine at {target} unreachable: {e}") })),
            )
                .into_response()
        }
    };
    let status = upstream.status();
    let mut out_headers = HeaderMap::new();
    for (k, v) in upstream.headers() {
        // Connection-framing headers belong to the upstream hop, not the
        // proxied response (same skip list the router's passthrough uses).
        if matches!(
            k.as_str(),
            "connection" | "transfer-encoding" | "keep-alive" | "content-length"
        ) {
            continue;
        }
        out_headers.append(k.clone(), v.clone());
    }
    let mut resp = Response::new(Body::from_stream(upstream.bytes_stream()));
    *resp.status_mut() = status;
    *resp.headers_mut() = out_headers;
    resp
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
        .route("/models/pull", post(delivery::handle_pull))
        .route("/status", get(handle_status))
        .route("/proxy/{*rest}", any(handle_proxy))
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

// Issue #56 enrollment-time binary bootstrap, deliberately narrower than the
// issue's gap 1: `cuttle --host only` / `model get` still downloads models into
// the coordinator's ~/.cuttle/models and never onto the worker — delivering
// models to a worker is #47/#61 territory and must not be smuggled in here.

/// What the join-time binary bootstrap decided to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapAction {
    /// Nothing to do: versions match, or the coordinator reported no version.
    UpToDate,
    /// Coordinator runs a different version. Warn (never refuse the join) and
    /// let the operator decide; a newer coordinator is offered via `upgrade`.
    WarnMismatch {
        local: String,
        coordinator: String,
    },
    /// `CUTTLE_NO_BOOTSTRAP=1` (or a cargo-installed binary): skip the
    /// download with this message instead.
    Skip {
        message: String,
    },
    /// Local binary is older than the coordinator's: download that pinned
    /// release with checksum verification via `upgrade`.
    UpgradeTo {
        from: String,
        to: String,
    },
}

/// Pure enrollment-time bootstrap decision (issue #56 gap 3: mixed versions
/// were never checked). Compares the worker's binary version against the
/// coordinator's `cuttle_version` from the join response:
///
/// - `CUTTLE_NO_BOOTSTRAP=1` or a cargo-installed binary → `Skip` (no network);
/// - no coordinator version reported → `UpToDate`;
/// - local newer or equal → `UpToDate` / `WarnMismatch` (warn, never refuse);
/// - local older → `UpgradeTo` the coordinator's pinned version.
pub fn bootstrap_decision(
    local_version: &str,
    coordinator_version: Option<&str>,
    no_bootstrap: bool,
    cargo_install: bool,
) -> BootstrapAction {
    if no_bootstrap {
        return BootstrapAction::Skip {
            message: "CUTTLE_NO_BOOTSTRAP=1 set — skipping binary bootstrap; \
                      mixed-version clusters are not checked automatically"
                .to_string(),
        };
    }
    if cargo_install {
        return BootstrapAction::Skip {
            message: "cuttle is a cargo install — upgrade with \
                      `cargo install cuttle-local-llm --force` instead of bootstrap download"
                .to_string(),
        };
    }
    let Some(coord) = coordinator_version.map(str::trim).filter(|s| !s.is_empty()) else {
        return BootstrapAction::UpToDate;
    };
    match upgrade::compare_versions(coord, local_version) {
        std::cmp::Ordering::Greater => BootstrapAction::UpgradeTo {
            from: local_version.to_string(),
            to: coord.to_string(),
        },
        std::cmp::Ordering::Less => BootstrapAction::WarnMismatch {
            local: local_version.to_string(),
            coordinator: coord.to_string(),
        },
        std::cmp::Ordering::Equal => BootstrapAction::UpToDate,
    }
}

/// Render a `BootstrapAction` for the CLI (one `println!` per line, no color).
pub fn render_bootstrap_action(action: &BootstrapAction) -> Vec<String> {
    match action {
        BootstrapAction::UpToDate => Vec::new(),
        BootstrapAction::Skip { message } => vec![format!("bin bootstrap skipped: {message}")],
        BootstrapAction::WarnMismatch { local, coordinator } => vec![
            format!("warning: version mismatch — worker is {local}, coordinator is {coordinator}"),
            "mixed-version clusters are not supported; align them with `cuttle upgrade` \
             (or pin the coordinator)"
                .to_string(),
        ],
        BootstrapAction::UpgradeTo { from, to } => vec![format!(
            "worker cuttle {from} is older than the coordinator's {to} — upgrading binary"
        )],
    }
}

/// Version handshake for the join response (issue #56 gap 3): the coordinator
/// puts its `cuttle_version` in the 200 join payload; compare it with this
/// binary and warn (never refuse) on mismatch. Prints both versions. Returns
/// the coordinator version when one was reported.
pub fn version_handshake(payload: &Value, local_version: &str) -> Option<String> {
    let coord = payload
        .get("cuttle_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let coord = coord?;
    match upgrade::compare_versions(coord, local_version) {
        std::cmp::Ordering::Equal => None,
        _ => {
            eprintln!(
                "warning: version mismatch — worker is {local_version}, coordinator is {coord} \
                 (join succeeded; mixed-version clusters are not supported)"
            );
            Some(coord.to_string())
        }
    }
}

/// Enrollment-time bootstrap entry point the CLI calls after a successful
/// join (issue #56). Reads `CUTTLE_NO_BOOTSTRAP`, skips cargo installs, and
/// when the worker binary is older than the coordinator's pinned version,
/// downloads that release through `upgrade::run` — the same SHA256SUMS-
/// verified, rollback-capable machinery `cuttle upgrade` uses.
pub async fn bootstrap_worker_binary(
    exe: &Path,
    coordinator_version: Option<&str>,
) -> Result<BootstrapAction> {
    let no_bootstrap = std::env::var("CUTTLE_NO_BOOTSTRAP")
        .ok()
        .is_some_and(|v| v.trim() == "1");
    let action = bootstrap_decision(
        upgrade::VERSION,
        coordinator_version,
        no_bootstrap,
        upgrade::is_cargo_install(exe),
    );
    if let BootstrapAction::UpgradeTo { to, .. } = &action {
        let settings = upgrade::Settings::from_env();
        let report = upgrade::run(
            &upgrade::Options {
                version: Some(to.clone()),
                check: false,
                rollback: false,
            },
            exe,
            upgrade::VERSION,
            &settings,
        )
        .await?;
        if matches!(report, upgrade::Report::UpToDate { .. }) {
            return Ok(BootstrapAction::UpToDate);
        }
    }
    Ok(action)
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
    use super::{
        advertise_url_from, bootstrap_decision, coordinator_unreachable, enrollment_write_failed,
        make_agent_app, render_bootstrap_action, slice_path, version_handshake, BootstrapAction,
    };
    use serde_json::json;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Response;
    use serde_json::Value;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn bootstrap_decision_warns_with_both_versions_on_mismatch() {
        // Worker ahead of the coordinator: warn with both versions, never refuse.
        let action = bootstrap_decision("0.9.0", Some("0.8.20"), false, false);
        assert_eq!(
            action,
            BootstrapAction::WarnMismatch {
                local: "0.9.0".to_string(),
                coordinator: "0.8.20".to_string(),
            }
        );
        let lines = render_bootstrap_action(&action);
        assert!(lines.iter().any(|l| l.contains("0.9.0") && l.contains("0.8.20")));

        // Worker behind the coordinator: the decision is to fetch the pinned version.
        let action = bootstrap_decision("0.8.19", Some("0.8.20"), false, false);
        assert_eq!(
            action,
            BootstrapAction::UpgradeTo {
                from: "0.8.19".to_string(),
                to: "0.8.20".to_string(),
            }
        );
    }

    #[test]
    fn bootstrap_decision_skips_without_network_when_opted_out_or_cargo_install() {
        let action = bootstrap_decision("0.8.19", Some("0.8.20"), true, false);
        assert!(matches!(action, BootstrapAction::Skip { .. }), "{action:?}");
        let text = render_bootstrap_action(&action).join("\n");
        assert!(text.contains("CUTTLE_NO_BOOTSTRAP"), "{text}");

        let action = bootstrap_decision("0.8.19", Some("0.8.20"), false, true);
        assert!(matches!(action, BootstrapAction::Skip { .. }), "{action:?}");
    }

    #[test]
    fn bootstrap_decision_is_up_to_date_when_versions_match_or_unreported() {
        assert_eq!(
            bootstrap_decision("0.8.20", Some("0.8.20"), false, false),
            BootstrapAction::UpToDate
        );
        assert_eq!(
            bootstrap_decision("0.8.20", None, false, false),
            BootstrapAction::UpToDate
        );
    }

    #[test]
    fn version_handshake_prints_both_versions_on_mismatch_and_none_on_match() {
        let payload = json!({ "ok": true, "cuttle_version": "0.8.20" });
        assert_eq!(version_handshake(&payload, "0.8.20"), None);
        assert_eq!(version_handshake(&payload, "0.8.19"), Some("0.8.20".to_string()));
        // A coordinator that reports no version must not warn.
        assert_eq!(version_handshake(&json!({ "ok": true }), "0.8.20"), None);
    }

    #[tokio::test]
    async fn join_flow_uses_the_bootstrap_decision_against_a_mock_coordinator() {
        // Seam: a mock coordinator answers POST /node/join with the same shape
        // as handle_join (including cuttle_version), mirroring rs_agent_probe's
        // mock server without touching that file.
        let app = axum::Router::new().route(
            "/node/join",
            axum::routing::post(|| async move {
                axum::Json(json!({
                    "ok": true,
                    "node": "worker",
                    "slice": {"node": "worker"},
                    "backends_found": [],
                    "cuttle_version": "99.0.0",
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (status, payload) =
            super::join(&format!("http://127.0.0.1:{port}"), "tok", "worker", port).await.unwrap();
        assert_eq!(status, 200);
        let coord = payload
            .get("cuttle_version")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        // The join flow's decision helper sees the stale local version against
        // the coordinator's pinned 99.0.0 and decides to upgrade.
        let action = bootstrap_decision("0.1.0", coord.as_deref(), false, false);
        assert_eq!(
            action,
            BootstrapAction::UpgradeTo {
                from: "0.1.0".to_string(),
                to: "99.0.0".to_string(),
            }
        );
        // And the opt-out short-circuits the same decision with no network call.
        assert!(matches!(
            bootstrap_decision("0.1.0", coord.as_deref(), true, false),
            BootstrapAction::Skip { .. }
        ));
    }

    // ---- Issue #60: agent data-plane proxy (/proxy/<host>/<backend>/<tail>) ----

    // Tests mutate process-wide HOME, so serialize them — and share the
    // cross-module HOME lock (daemon master_key_tests, nodes join tests also
    // mutate HOME; cargo runs lib tests on parallel threads).
    fn lock_proxy_home() -> std::sync::MutexGuard<'static, ()> {
        crate::daemon::master_key_tests::MASTER_KEY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Point HOME at `home` and write it a slice.json with the given content.
    /// Must be called while holding the HOME lock; slice_path() is resolved
    /// after HOME is set.
    fn install_fake_slice(home: &Path, slice: &Value) {
        std::env::set_var("HOME", home);
        let dir = home.join(".cuttle").join("agent");
        fs::create_dir_all(&dir).unwrap();
        fs::write(slice_path(), slice.to_string()).unwrap();
    }

    /// A loopback-only "engine": /v1/models lists models, /v1/chat/completions
    /// echoes the request body and content-type back, and every hit is counted.
    async fn spawn_mock_engine(hits: Arc<AtomicUsize>) -> u16 {
        let get_hits = hits.clone();
        let post_hits = hits.clone();
        let app = axum::Router::new()
            .route(
                "/v1/models",
                axum::routing::get(move || {
                    let hits = get_hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        axum::Json(json!({ "object": "list", "data": [] }))
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                axum::routing::post(
                    move |headers: HeaderMap, body: axum::body::Bytes| {
                        let hits = post_hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let mut resp = Response::new(axum::body::Body::from(body));
                            *resp.status_mut() = StatusCode::OK;
                            if let Some(ct) = headers.get("content-type") {
                                if let Ok(v) = ct.to_str() {
                                    if let Ok(hv) = v.parse() {
                                        resp.headers_mut().insert("content-type", hv);
                                    }
                                }
                            }
                            resp
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    /// Serve make_agent_app on a loopback port; returns the port.
    async fn spawn_agent(token: &str) -> u16 {
        let app = make_agent_app(token, None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    fn worker_slice(gateway_port: u16) -> Value {
        json!({
            "node": "worker",
            "backends": {
                "omlx": {
                    "control_url": format!("http://127.0.0.1:{gateway_port}"),
                    "gateway_url": format!("http://127.0.0.1:{gateway_port}/v1")
                }
            }
        })
    }

    #[allow(clippy::await_holding_lock)] // current-thread test: the lock only serializes env mutation across parallel lib tests
    #[tokio::test]
    async fn proxy_reaches_a_loopback_engine_through_the_agent_with_the_token() {
        let _guard = lock_proxy_home();
        let hits = Arc::new(AtomicUsize::new(0));
        let engine_port = spawn_mock_engine(hits.clone()).await;
        let dir = tempfile::TempDir::new().unwrap();
        install_fake_slice(dir.path(), &worker_slice(engine_port));
        let agent_port = spawn_agent("tok").await;

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{agent_port}/proxy/worker/omlx/models"))
            .header("X-Cuttle-Token", "tok")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "body: {}", resp.text().await.unwrap());
        let v: Value = resp.json().await.unwrap();
        assert_eq!(v["object"], json!("list"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[allow(clippy::await_holding_lock)] // current-thread test: the lock only serializes env mutation across parallel lib tests
    #[tokio::test]
    async fn proxy_without_the_token_is_401_and_never_reaches_the_engine() {
        let _guard = lock_proxy_home();
        let hits = Arc::new(AtomicUsize::new(0));
        let engine_port = spawn_mock_engine(hits.clone()).await;
        let dir = tempfile::TempDir::new().unwrap();
        install_fake_slice(dir.path(), &worker_slice(engine_port));
        let agent_port = spawn_agent("tok").await;

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{agent_port}/proxy/worker/omlx/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[allow(clippy::await_holding_lock)] // current-thread test: the lock only serializes env mutation across parallel lib tests
    #[tokio::test]
    async fn proxy_unknown_host_or_backend_pair_is_404_no_open_relay() {
        let _guard = lock_proxy_home();
        let hits = Arc::new(AtomicUsize::new(0));
        let engine_port = spawn_mock_engine(hits.clone()).await;
        let dir = tempfile::TempDir::new().unwrap();
        install_fake_slice(dir.path(), &worker_slice(engine_port));
        let agent_port = spawn_agent("tok").await;
        let client = reqwest::Client::new();

        // Host is not this node.
        let resp = client
            .get(format!("http://127.0.0.1:{agent_port}/proxy/other/omlx/models"))
            .header("X-Cuttle-Token", "tok")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        // Backend is unknown on this node.
        let resp = client
            .get(format!("http://127.0.0.1:{agent_port}/proxy/worker/nosuch/models"))
            .header("X-Cuttle-Token", "tok")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[allow(clippy::await_holding_lock)] // current-thread test: the lock only serializes env mutation across parallel lib tests
    #[tokio::test]
    async fn proxy_forwards_post_body_and_content_type_verbatim() {
        let _guard = lock_proxy_home();
        let hits = Arc::new(AtomicUsize::new(0));
        let engine_port = spawn_mock_engine(hits.clone()).await;
        let dir = tempfile::TempDir::new().unwrap();
        install_fake_slice(dir.path(), &worker_slice(engine_port));
        let agent_port = spawn_agent("tok").await;

        let payload = json!({
            "model": "bonsai",
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let resp = reqwest::Client::new()
            .post(format!(
                "http://127.0.0.1:{agent_port}/proxy/worker/omlx/chat/completions"
            ))
            .header("X-Cuttle-Token", "tok")
            .header("content-type", "application/json")
            .body(payload.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let echoed: Value = resp.json().await.unwrap();
        assert_eq!(echoed, payload);
        assert_eq!(ct.as_deref(), Some("application/json"));
    }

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
