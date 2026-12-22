use anyhow::{anyhow, Result};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    middleware,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

use crate::controller::downloads::DownloadStore;
use crate::controller::runtime::{Controller, HostChoice};
use crate::daemon::shutdown_signal;
use crate::render::render_controller;
use crate::schema::load_and_validate;

#[derive(Clone)]
pub struct AppState {
    pub controller: Arc<Controller>,
    pub site_path: Option<PathBuf>,
    pub downloads: Arc<DownloadStore>,
}

pub fn build_config(site_path: Option<&Path>, config_path: Option<&Path>) -> Result<Value> {
    if let Some(cfg) = config_path {
        let text = fs::read_to_string(cfg)?;
        return Ok(serde_json::from_str(&text)?);
    }
    let site_p = site_path.ok_or_else(|| anyhow!("one of site_path or config_path is required"))?;
    let site = load_and_validate(site_p)?;
    render_controller(&site)
}

#[derive(Deserialize)]
struct EnsureQuery {
    model: Option<String>,
    wait_ms: Option<u64>,
    mode: Option<String>,
    respect_host_cap: Option<bool>,
    /// `host=count` pairs, comma-separated, from the router's live streams.
    inflight: Option<String>,
    /// Preferred host for session-sticky KV cache affinity.
    preferred_host: Option<String>,
    /// Restrict cold admission to this host, including supervised engines.
    required_host: Option<String>,
}

#[derive(Deserialize)]
struct UnloadQuery {
    model: Option<String>,
    force: Option<bool>,
    /// `host=count` pairs, comma-separated, from the router's live streams.
    inflight: Option<String>,
}

#[derive(Deserialize)]
struct SweepQuery {
    idle_minutes: Option<f64>,
}

#[derive(Deserialize)]
struct ProbeNodesQuery {
    node: Option<String>,
}

async fn healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({ "status": "ok", "role": "coordinator" })),
    )
}

async fn handle_reload(State(state): State<AppState>) -> impl IntoResponse {
    let Some(site_path) = &state.site_path else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "controller started without --site" })),
        );
    };
    match build_config(Some(site_path), None) {
        Ok(cfg) => {
            state.controller.reload(cfg).await;
            (StatusCode::OK, Json(json!({ "ok": true })))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
struct StateQuery {
    backend: Option<String>,
    #[serde(default)]
    backends_only: bool,
}

async fn handle_state(State(state): State<AppState>, Query(q): Query<StateQuery>) -> impl IntoResponse {
    let snapshot = state.controller.state_for(q.backend.as_deref(), q.backends_only).await;
    (StatusCode::OK, Json(snapshot))
}

async fn handle_status(State(state): State<AppState>) -> impl IntoResponse {
    let snap = crate::status::build_controller_status(
        &state.controller,
        state.site_path.as_deref(),
    )
    .await;
    (StatusCode::OK, Json(snap))
}

async fn handle_ensure(
    State(state): State<AppState>,
    Query(q): Query<EnsureQuery>,
) -> impl IntoResponse {
    let Some(model) = q.model.filter(|m| !m.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model required" })),
        );
    };
    let check_only = q.mode.as_deref() == Some("check");
    let respect_host_cap = q.respect_host_cap.unwrap_or(false);
    let host_inflight = q
        .inflight
        .as_deref()
        .map(crate::controller::runtime::parse_host_inflight)
        .unwrap_or_default();
    let (code, payload) = state
        .controller
        .ensure_placement(
            &model,
            q.wait_ms,
            check_only,
            respect_host_cap,
            &host_inflight,
            match q.required_host.as_deref() {
                Some(host) => HostChoice::Require(host),
                None => HostChoice::Prefer(q.preferred_host.as_deref()),
            },
        )
        .await;
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(payload))
}

async fn handle_unload(
    State(state): State<AppState>,
    Query(q): Query<UnloadQuery>,
) -> impl IntoResponse {
    let Some(model) = q.model.filter(|m| !m.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model required" })),
        );
    };
    let force = q.force.unwrap_or(false);
    let host_inflight = q
        .inflight
        .as_deref()
        .map(crate::controller::runtime::parse_host_inflight)
        .unwrap_or_default();
    let (code, payload) = state
        .controller
        .unload_with_inflight(&model, force, &host_inflight)
        .await;
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(payload))
}

async fn handle_sweep(
    State(state): State<AppState>,
    Query(q): Query<SweepQuery>,
) -> impl IntoResponse {
    let payload = state.controller.sweep(q.idle_minutes).await;
    (StatusCode::OK, Json(payload))
}

async fn handle_unload_all(State(state): State<AppState>) -> impl IntoResponse {
    (StatusCode::OK, Json(state.controller.unload_all().await))
}

async fn dial_back(url: String) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()
    else {
        return false;
    };
    client
        .get(&url)
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

async fn handle_node_join(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let Some(site_path) = &state.site_path else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "controller started without --site" })),
        );
    };
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "invalid JSON body" })),
                )
            }
        }
    };
    let (code, payload) = crate::nodes::handle_join_with_probe(
        site_path,
        &parsed,
        dial_back,
        crate::nodes::fetch_agent_fingerprint,
    )
    .await;
    if code == 200 {
        if let Ok(cfg) = build_config(Some(site_path), None) {
            state.controller.reload(cfg).await;
        }
    }
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(payload))
}

/// Coordinator-served worker install script (issue #104 part 1): a
/// `curl | sh` one-liner for no-SSH air-gapped installs. Unauthenticated by
/// design — same posture as `/node/join`; the enrollment step inside the
/// script still requires a valid pairing code. Pure function so tests can
/// assert on the rendered text without a server.
pub fn render_bootstrap_sh(default_coordinator: &str) -> String {
    let version = crate::upgrade::VERSION;
    format!(
        r#"#!/bin/sh
# cuttle worker bootstrap — served by the coordinator (issue #104).
# Install this machine as a cuttle worker with no SSH access:
#
#   curl -fsSL <coordinator>/bootstrap.sh | sh            # install only
#   curl -fsSL <coordinator>/bootstrap.sh | sh -s -- CODE # install + join
#
# CODE is the pairing code from `cuttle node add` on the coordinator. This
# endpoint is unauthenticated (like /node/join); the join step itself still
# requires the valid pairing code, so a stranger who runs this script without
# a code only gets a pinned binary, not enrollment.
# The script pins the release this coordinator runs; it never deletes
# anything already installed.
set -eu

COORDINATOR_URL="${{COORDINATOR_URL:-{default_coordinator}}}"
VERSION="{version}"
ARCHIVE_BASE="https://github.com/{repo}/releases/download/v{version}"
INSTALL_DIR="${{INSTALL_DIR:-$HOME/.local/bin}}"

echo "[bootstrap] cuttle {version} from ${{COORDINATOR_URL}}"

# --- OS/arch guard: fail fast on platforms without a published release ---
OS=$(uname -s)
ARCH=$(uname -m)
TRIPLE=""
case "$OS" in
  Darwin)
    if [ "$ARCH" = "arm64" ]; then
      TRIPLE="aarch64-apple-darwin"
    fi
    ;;
  Linux)
    case "$ARCH" in
      x86_64) TRIPLE="x86_64-unknown-linux-gnu" ;;
      aarch64 | arm64) TRIPLE="aarch64-unknown-linux-gnu" ;;
    esac
    ;;
esac
if [ -z "$TRIPLE" ]; then
  echo "[bootstrap] unsupported platform: $OS/$ARCH" >&2
  echo "[bootstrap] cuttle publishes macOS arm64 and Linux x86_64/arm64 only" >&2
  exit 1
fi

echo "[bootstrap] target $TRIPLE"
ARCHIVE="cuttle-${{VERSION}}-${{TRIPLE}}.tar.gz"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

echo "[bootstrap] downloading $ARCHIVE"
curl -fsSL -o "$TMP/$ARCHIVE" "$ARCHIVE_BASE/$ARCHIVE"
curl -fsSL -o "$TMP/{sums}" "$ARCHIVE_BASE/{sums}"

# --- checksum verification: mirror the release SHA256SUMS the `cuttle
# upgrade` path verifies against (src/upgrade.rs). Fail if no sha256 tool
# exists — never install an unverified binary. ---
if command -v sha256sum >/dev/null 2>&1; then
  SUM="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
  SUM="shasum -a 256"
else
  echo "[bootstrap] no sha256sum/shasum available; refusing unverified install" >&2
  exit 1
fi
EXPECTED=$(awk -v f="$ARCHIVE" '$2 == f || $2 == "*" f {{ print $1 }}' "$TMP/{sums}")
if [ -z "$EXPECTED" ]; then
  echo "[bootstrap] {sums} has no entry for $ARCHIVE" >&2
  exit 1
fi
(cd "$TMP" && $SUM -c <<EOF
$EXPECTED  $ARCHIVE
EOF
)
echo "[bootstrap] checksum OK"

echo "[bootstrap] extracting"
tar -xzf "$TMP/$ARCHIVE" -C "$TMP"
mkdir -p "$INSTALL_DIR"
cp "$TMP/cuttle" "$INSTALL_DIR/cuttle"
chmod +x "$INSTALL_DIR/cuttle"
echo "[bootstrap] installed $INSTALL_DIR/cuttle"

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) echo "[bootstrap] note: add $INSTALL_DIR to your PATH" ;;
esac

# --- optional enrollment: pairing code as the script's first argument ---
if [ -n "${{1:-}}" ]; then
  echo "[bootstrap] joining cluster with pairing code $1"
  "$INSTALL_DIR/cuttle" join "$1" --coordinator "$COORDINATOR_URL" --no-prompt
fi

echo "[bootstrap] done"
"#,
        repo = crate::upgrade::DEFAULT_REPO,
        sums = crate::upgrade::SUMS_ASSET,
        default_coordinator = default_coordinator,
        version = version,
    )
}

async fn handle_bootstrap_sh(headers: axum::http::HeaderMap) -> impl IntoResponse {
    // No handler builds absolute coordinator URLs today, so the script takes
    // COORDINATOR_URL as an env override with the request's Host header as
    // the sane default (issue #104 instruction).
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let script = render_bootstrap_sh(&format!("http://{host}"));
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
        script,
    )
}

async fn handle_nodes_probe(
    State(state): State<AppState>,
    Query(q): Query<ProbeNodesQuery>,
) -> impl IntoResponse {
    let Some(site_path) = &state.site_path else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "controller started without --site" })),
        );
    };
    match crate::nodes::probe_enrolled_nodes(site_path, q.node.as_deref()).await {
        Ok(res) => {
            if !res.updated_nodes.is_empty() {
                if let Ok(cfg) = build_config(Some(site_path), None) {
                    state.controller.reload(cfg).await;
                }
            }
            let payload = serde_json::to_value(res).unwrap_or_else(|_| json!({}));
            (StatusCode::OK, Json(payload))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

async fn handle_downloads_list(State(state): State<AppState>) -> impl IntoResponse {
    (StatusCode::OK, Json(state.downloads.list_json()))
}

async fn handle_download_get(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    match state.downloads.get_json(&id) {
        Some(job) => (StatusCode::OK, Json(job)),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("no such download job: {id}") })),
        ),
    }
}

async fn handle_downloads_submit(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let plan: crate::model_get::install::InstallRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("invalid install plan: {e}") })),
            )
        }
    };
    match state.downloads.submit(plan) {
        Ok(id) => (StatusCode::OK, Json(json!({ "job_id": id }))),
        Err(active_id) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "a download job is already running",
                "job_id": active_id,
            })),
        ),
    }
}

async fn handle_download_cancel(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    use crate::controller::downloads::CancelOutcome;
    match state.downloads.cancel(&id) {
        CancelOutcome::Cancelled => (StatusCode::OK, Json(json!({ "job_id": id, "status": "cancelled" }))),
        CancelOutcome::NotFound => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("no such download job: {id}") })),
        ),
        CancelOutcome::NotRunning => (
            StatusCode::CONFLICT,
            Json(json!({ "error": format!("download job {id} is not running") })),
        ),
    }
}

pub fn make_router(controller: Arc<Controller>, site_path: Option<PathBuf>) -> Router {
    let downloads = DownloadStore::new(crate::controller::downloads::default_executor());
    make_router_with_store(controller, site_path, downloads, None)
}

pub fn make_router_with_store(
    controller: Arc<Controller>,
    site_path: Option<PathBuf>,
    downloads: Arc<DownloadStore>,
    master_key: Option<String>,
) -> Router {
    let auth_site = site_path.clone();
    let state = AppState {
        controller,
        site_path,
        downloads,
    };
    let app = Router::new()
        .route("/", get(healthz))
        .route("/healthz", get(healthz))
        .route("/reload", get(handle_reload).post(handle_reload))
        .route("/state", get(handle_state))
        .route("/status", get(handle_status))
        .route("/ensure", get(handle_ensure).post(handle_ensure))
        .route("/unload", get(handle_unload).post(handle_unload))
        .route("/sweep", get(handle_sweep).post(handle_sweep))
        .route("/unload-all", get(handle_unload_all).post(handle_unload_all))
        .route("/node/join", get(handle_node_join).post(handle_node_join))
        .route("/bootstrap.sh", get(handle_bootstrap_sh))
        .route(
            "/downloads",
            get(handle_downloads_list).post(handle_downloads_submit),
        )
        .route("/downloads/{id}", get(handle_download_get))
        .route("/downloads/{id}/cancel", post(handle_download_cancel))
        .route(
            "/nodes/probe",
            get(handle_nodes_probe).post(handle_nodes_probe),
        )
        .with_state(state);
    app.layer(middleware::from_fn(move |req, next| {
        let token = master_key.clone();
        let site = auth_site.clone();
        async move { controller_auth(req, next, token, site).await }
    }))
}

/// Whether a controller request may proceed (issue #57).
///
/// Read-only routes stay open. Mutating routes from another machine need the
/// gateway master key. Loopback callers are exempt: they can read
/// cluster.yaml, and the reported risk is a LAN peer unloading models.
/// Download status is read-only (GET); submitting a download is a mutation
/// (disk + cluster.yaml changes) and stays gated for LAN peers.
fn controller_request_allowed(
    path: &str,
    method: &axum::http::Method,
    peer_is_loopback: bool,
    presented: Option<&str>,
    token: &str,
) -> bool {
    let public = matches!(
        path,
        "/" | "/healthz" | "/state" | "/status" | "/bootstrap.sh" | "/node/join"
    ) || path.starts_with("/vitals")
        || (path == "/downloads" || path.starts_with("/downloads/"))
            && method == axum::http::Method::GET;
    public || peer_is_loopback || (!token.is_empty() && presented == Some(token))
}

/// Gate mutating controller routes on the gateway master key (issue #57).
async fn controller_auth(
    req: axum::extract::Request,
    next: axum::middleware::Next,
    token: Option<String>,
    site: Option<PathBuf>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = req.uri().path().to_string();
    let peer_is_loopback = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|ci| ci.0.ip().is_loopback());
    let presented = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    if controller_request_allowed(&path, req.method(), peer_is_loopback, None, "") {
        return next.run(req).await;
    }
    // Resolve at the point of use so rotation takes effect without a restart.
    // Missing configuration never grants an unknown or remote peer access.
    if presented.is_some() {
        let token = token.or_else(|| {
            crate::schema::resolve_master_key(site.as_deref()).ok().map(|k| k.key)
        });
        if token.as_deref().is_some_and(|k| {
            controller_request_allowed(&path, req.method(), false, presented, k)
        }) {
            return next.run(req).await;
        }
    }
    (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response()
}

pub async fn run_server(
    controller: Arc<Controller>,
    host: &str,
    port: u16,
    sweep_seconds: Option<f64>,
    site_path: Option<PathBuf>,
) -> Result<()> {
    let seconds = match sweep_seconds {
        Some(s) => s,
        None => controller.config_snapshot().await.sweep_seconds,
    };
    let sweeper_ctl = controller.clone();
    tokio::spawn(async move {
        let dur = Duration::from_secs_f64(seconds.max(1.0));
        loop {
            tokio::time::sleep(dur).await;
            let res = sweeper_ctl.sweep(None).await;
            if res
                .get("unloaded")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            {
                println!("sweep: {res}");
            }
        }
    });

    let cluster_name = site_path
        .as_deref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|t| serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&t).ok())
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(ToString::to_string));
    let _discovery = crate::discovery::start_coordinator_discovery(port, cluster_name).await;

    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr).await?;
    println!("cuttle controller on {host}:{port} (sweep {seconds}s)");
    if let Some(path) = site_path.clone() {
        tokio::spawn(crate::devices::watch(path));
    }
    let app = make_router(controller, site_path);
    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

#[cfg(test)]
mod auth_tests {
    use super::controller_request_allowed;

    use axum::http::Method;

    #[test]
    fn read_only_routes_stay_open() {
        for path in ["/healthz", "/state", "/status", "/vitals", "/bootstrap.sh"] {
            assert!(
                controller_request_allowed(path, &Method::GET, false, None, "sk"),
                "{path}"
            );
        }
    }

    #[test]
    fn download_status_is_readable_but_submission_is_gated() {
        assert!(controller_request_allowed("/downloads", &Method::GET, false, None, "sk"));
        assert!(controller_request_allowed(
            "/downloads/dl-1",
            &Method::GET,
            false,
            None,
            "sk"
        ));
        assert!(!controller_request_allowed("/downloads", &Method::POST, false, None, "sk"));
        assert!(!controller_request_allowed("/downloads", &Method::POST, false, Some("nope"), "sk"));
        assert!(controller_request_allowed("/downloads", &Method::POST, false, Some("sk"), "sk"));
        // Issue #61: cancelling a download is a mutation, so LAN peers need
        // the master key; loopback stays exempt.
        assert!(!controller_request_allowed(
            "/downloads/dl-1/cancel",
            &Method::POST,
            false,
            None,
            "sk"
        ));
        assert!(controller_request_allowed(
            "/downloads/dl-1/cancel",
            &Method::POST,
            false,
            Some("sk"),
            "sk"
        ));
        assert!(controller_request_allowed(
            "/downloads/dl-1/cancel",
            &Method::POST,
            true,
            None,
            "sk"
        ));
    }

    #[test]
    fn lan_peer_needs_the_master_key() {
        // Probing enrolled nodes writes discovered inventory into cluster.yaml.
        for method in [Method::GET, Method::POST] {
            assert!(!controller_request_allowed("/nodes/probe", &method, false, None, "sk"));
        }
        assert!(!controller_request_allowed(
            "/unload-all",
            &Method::POST,
            false,
            None,
            "sk"
        ));
        assert!(!controller_request_allowed(
            "/unload-all",
            &Method::POST,
            false,
            Some("nope"),
            "sk"
        ));
        assert!(controller_request_allowed(
            "/unload-all",
            &Method::POST,
            false,
            Some("sk"),
            "sk"
        ));
    }

    #[test]
    fn loopback_is_exempt() {
        assert!(controller_request_allowed(
            "/unload-all",
            &Method::POST,
            true,
            None,
            "sk"
        ));
    }
}

#[cfg(test)]
mod server_auth_tests {
    use super::*;
    use crate::daemon::master_key_tests::{cluster_yaml, setup_env, write_key_file};

    async fn start(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // Serialize process-wide HOME/key fixtures.
    async fn controller_auth_contract_for_missing_remote_and_local_peers() {
        let env = setup_env();
        let path = cluster_yaml(env.dir.path(), None);
        let app = || make_router(Arc::new(Controller::new(json!({}))), Some(path.clone()));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mutation = |base: &str| client.post(format!("{base}/unload-all"));
        let unknown = start(app()).await;
        assert_eq!(mutation(&unknown).send().await.unwrap().status(), 401);
        assert_eq!(client.get(format!("{unknown}/healthz")).send().await.unwrap().status(), 200);
        let remote = start(app().layer(axum::Extension(axum::extract::ConnectInfo(
            "192.0.2.5:9876".parse::<std::net::SocketAddr>().unwrap(),
        )))).await;
        assert_eq!(mutation(&remote).bearer_auth("other").send().await.unwrap().status(), 401);
        let join = client.post(format!("{remote}/node/join")).body("invalid").send().await.unwrap();
        assert_eq!(join.status(), 400, "enrollment must reach its own validation");
        cluster_yaml(env.dir.path(), Some("legacy"));
        assert_eq!(mutation(&remote).bearer_auth("legacy").send().await.unwrap().status(), 200);
        write_key_file(env.dir.path(), "private");
        assert_eq!(mutation(&remote).bearer_auth("legacy").send().await.unwrap().status(), 401);
        assert_eq!(mutation(&remote).bearer_auth("private").send().await.unwrap().status(), 200);
        std::env::set_var("CUTTLE_MASTER_KEY", "environment");
        assert_eq!(mutation(&remote).bearer_auth("environment").send().await.unwrap().status(), 200);
        assert_eq!(mutation(&remote).bearer_auth("private").send().await.unwrap().status(), 401);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let local = app();
        tokio::spawn(async move {
            axum::serve(listener, local.into_make_service_with_connect_info::<std::net::SocketAddr>())
                .await.unwrap()
        });
        assert_eq!(mutation(&url).send().await.unwrap().status(), 200);
    }
}
