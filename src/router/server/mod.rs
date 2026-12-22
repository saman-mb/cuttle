//! Router HTTP server: config, sticky-tier session affinity, scheduling,
//! and the axum app. Split into submodules (issue #63); the `RouterConfig`
//! and `RouterService` core lives here.

mod classify;
mod forward;
mod guards;
mod handlers;
#[cfg(test)]
mod recovery_tests;
mod sticky;

pub use classify::{
    build_classify_context, build_classifier_instruction, build_session_classify_context,
    conversation_need_tokens, estimate_tokens, extract_last_user, is_stub_message, model_fits,
    tier_candidates,
};
pub use handlers::extract_responses_prompt;
pub use sticky::{resolve_sticky_path, session_prompt_key, sticky_key, ClassifyHit, StickyTiers};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

#[cfg(test)]
use axum::body::{Body, Bytes};
#[cfg(test)]
use axum::http::{HeaderMap, HeaderName, HeaderValue};
#[cfg(test)]
use axum::routing::post;
#[cfg(test)]
use axum::Router as AxumRouter;
#[cfg(test)]
use forward::{canonical_model_name, forward_upstream, inject_cuttle_metadata};
#[cfg(test)]
use handlers::{handle_model_request, AppState};
#[cfg(test)]
use tokio::net::TcpListener;

use classify::{apply_floors, message_text, msg_role, tier_rank};
use guards::{ensure_refusal_is_busy, with_refusal_reason};

use crate::router::scheduler::{ClusterScheduler, LeaseGuard, ScheduleRequest, TelemetrySnapshot};
use crate::router::telemetry::TelemetryStore;

pub const HEAVY_KEYWORDS: &[&str] = &[
    "architect",
    "design",
    "strateg",
    "research",
    "refactor",
    "migrat",
    "synthesi",
    "trade-off",
    "cross-repo",
    "novel",
];

#[derive(Debug, Clone, PartialEq)]
struct EvaluatorPlacement {
    backend: String,
    model_id: String,
    memory_gb: Option<f64>,
}

impl EvaluatorPlacement {
    fn resolve(config: &Value, url: &str, model: &str) -> Option<Self> {
        let address = reqwest::Url::parse(url).ok()?;
        let host = address.host_str()?.trim_matches(['[', ']']);
        let local = matches!(host, "localhost" | "host.docker.internal")
            || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if !local || model.is_empty() || !crate::render::host_is_local(url) {
            return None;
        }
        let mut matches = config["placements"].as_array()?.iter().filter(|p| {
            (p["model"] == model || p["model_id"] == model)
                && p["coordinator"] != false
                && ["gateway_url", "control_url"].iter().any(|key| {
                    p[*key].as_str().and_then(|v| reqwest::Url::parse(v).ok())
                        .is_some_and(|u| u.origin() == address.origin())
                })
        });
        let p = matches.next()?;
        if matches.next().is_some() {
            return None; // ambiguous placement
        }
        let host = p["host"].as_str().filter(|s| !s.is_empty())?;
        let backend = p["backend"].as_str().filter(|s| !s.is_empty())?;
        Some(Self {
            backend: format!("{host}/{backend}"),
            model_id: p["model_id"].as_str().filter(|s| !s.is_empty())?.to_owned(),
            memory_gb: p["memory_gb"].as_f64().filter(|n| *n > 0.0),
        })
    }

    fn fits(&self, snapshot: &Value) -> bool {
        let entry = &snapshot["backends"][&self.backend];
        let Some(collected) = entry["probed_at"].as_f64() else { return false };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
        if !(0.0..=3.0).contains(&(now - collected)) || !entry["error"].is_null() {
            return false;
        }
        let Some(loaded) = entry["models"].as_array() else { return false };
        if loaded.iter().any(|m| m["id"] == self.model_id) {
            return true;
        }
        let ceiling = entry["soft_gb"].as_f64().or_else(|| entry["max_gb"].as_f64());
        let (Some(used), Some(limit), Some(size), Some(reserve)) = (
            entry["used_gb"].as_f64(), ceiling, self.memory_gb, snapshot["headroom_gb"].as_f64(),
        ) else { return false };
        entry["active_requests"] == 0 && entry["activity_error"].is_null()
            && entry["pressure"].as_str().is_none_or(|p| matches!(p, "ok" | "normal" | ""))
            && used >= 0.0 && reserve >= 0.0 && used + size + reserve <= limit
    }
}

#[derive(Debug, Clone)]
pub struct RouterConfig {
    pub controller_url: String,
    pub decisioning_url: String,
    evaluator: Option<EvaluatorPlacement>,
    pub active_mode: String,
    pub decision_method: String,
    pub decisioning_model: String,
    pub decisioning_api_key: String,
    pub decisioning_api_key_env: String,
    /// Issue #127: master API key gating every router endpoint via the
    /// `x-api-key` header. Empty means no key is configured: loopback
    /// clients keep working, remote clients are refused (fail closed).
    pub router_api_key: String,
    pub tier_order: Vec<String>,
    pub tiers: HashMap<String, Vec<String>>,
    pub criteria: HashMap<String, String>,
    /// SHA-256 of `tier_order`, tier membership, and criteria. Sticky tiers
    /// are cleared on reload when this changes.
    pub routing_hash: String,
    pub default_tier: String,
    pub wait_ms: HashMap<String, u64>,
    /// Issue #16: total wait-and-retry budget (ms) for busy 409s from the
    /// controller `/ensure` guard. 0 disables the retry (refuse immediately).
    pub busy_retry_ms: u64,
    /// Issue #132: base delay (ms) of the first busy-retry backoff step; each
    /// later attempt doubles it (2^attempt) with jitter, capped at
    /// `busy_retry_ms`. An upstream `Retry-After` header, when present, wins
    /// over the computed backoff (still within the budget).
    pub busy_retry_base_ms: u64,
    /// Issue #132: cluster-wide cap (ms) on busy-retry sleep time shared by
    /// all concurrent guards per one-second window, so parallel callers
    /// cannot exceed the retry budget together. Defaults to 4x
    /// `busy_retry_ms`.
    pub busy_retry_budget_ms: u64,
    pub fail_open: bool,
    pub model_nodes: HashMap<String, String>,
    /// Declared context window per model. Absent means unknown — never reject.
    pub contexts: HashMap<String, u64>,
    /// Placement hosts per model, in declaration order. The first host is the
    /// plain deployment name; later hosts are `model@host` aliases.
    pub model_hosts: HashMap<String, Vec<String>>,
    /// Issue #40: tools-bearing / large-conversation floor tier (default "normal").
    pub agentic_floor: Option<String>,
    /// Issue #40: token estimate above which the agentic floor applies.
    pub context_floor_tokens: u64,
    /// Issue #40: request header that can pin a tier explicitly.
    pub tier_header: String,
    pub direct_local_proxy: bool,
    pub queue_timeout_ms: u64,
    /// Issue #126: overall wall-clock budget (ms) for one upstream forward —
    /// connect, response headers, and every streamed chunk. A forward that
    /// exceeds it is terminated, the lease released, and a 504 returned.
    pub upstream_request_timeout_ms: u64,
    /// Issue #126: per-chunk idle timeout (ms) for upstream responses. A
    /// stream that yields no chunk within this window is treated as wedged
    /// even when the overall budget has not elapsed.
    pub upstream_idle_timeout_ms: u64,
}

/// Canonical hash of the routing generation sticky tiers are bound to.
/// Map keys are sorted so a reload of the same membership does not clear.
fn routing_fingerprint(
    tier_order: &[String],
    tiers: &HashMap<String, Vec<String>>,
    criteria: &HashMap<String, String>,
) -> String {
    let mut tier_names: Vec<&String> = tiers.keys().collect();
    tier_names.sort_unstable();
    let mut tier_map = serde_json::Map::new();
    for name in tier_names {
        tier_map.insert(name.clone(), json!(tiers[name]));
    }
    let mut criteria_names: Vec<&String> = criteria.keys().collect();
    criteria_names.sort_unstable();
    let mut criteria_map = serde_json::Map::new();
    for name in criteria_names {
        criteria_map.insert(name.clone(), json!(criteria[name]));
    }
    let canonical = json!({
        "criteria": Value::Object(criteria_map),
        "tier_order": tier_order,
        "tiers": Value::Object(tier_map),
    });
    let bytes = serde_json::to_vec(&canonical).expect("routing fingerprint");
    hex::encode(Sha256::digest(bytes))
}

impl RouterConfig {
    pub fn node_for(&self, model: &str) -> String {
        self.model_nodes
            .get(model)
            .cloned()
            .unwrap_or_else(|| "unknown".to_string())
    }

    pub fn from_value(v: &Value) -> Self {
        let env_str = |key: &str| std::env::var(key).ok().filter(|s| !s.is_empty());
        let val_str = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };

        let controller_url = env_str("CONTROLLER_URL")
            .unwrap_or_else(|| val_str("controller_url"))
            .trim_end_matches('/')
            .to_string();
        let decisioning_url = env_str("DECISIONING_URL")
            .unwrap_or_else(|| {
                let d = val_str("decisioning_url");
                if !d.is_empty() {
                    d
                } else {
                    val_str("classifier_url")
                }
            })
            .trim_end_matches('/')
            .to_string();
        let decisioning_model = {
            let d = val_str("decisioning_model");
            if !d.is_empty() {
                d
            } else {
                val_str("classifier_model")
            }
        };

        let tier_order: Vec<String> = v
            .get("tier_order")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let tiers = v
            .get("tiers")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .map(|(k, arr)| {
                        let members = arr
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(ToString::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        (k.clone(), members)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let criteria = v
            .get("criteria")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, val)| Some((k.clone(), val.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let wait_ms = v
            .get("wait_ms")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, val)| Some((k.clone(), val.as_u64()?)))
                    .collect()
            })
            .unwrap_or_default();

        let model_nodes = v
            .get("model_nodes")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, val)| Some((k.clone(), val.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let contexts = v
            .get("contexts")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, val)| Some((k.clone(), val.as_u64()?)))
                    .collect()
            })
            .unwrap_or_default();

        let busy_retry_ms = v
            .get("busy_retry_ms")
            .and_then(|x| x.as_u64())
            .unwrap_or(1500);
        let busy_retry_base_ms = v
            .get("busy_retry_base_ms")
            .and_then(|x| x.as_u64())
            .unwrap_or(150);
        let busy_retry_budget_ms = v
            .get("busy_retry_budget_ms")
            .and_then(|x| x.as_u64())
            .unwrap_or(busy_retry_ms.saturating_mul(4));

        Self {
            controller_url,
            evaluator: EvaluatorPlacement::resolve(v, &decisioning_url, &decisioning_model),
            decisioning_url,
            decisioning_model,
            active_mode: val_str("active_mode"),
            decision_method: val_str("decision_method"),
            decisioning_api_key: val_str("decisioning_api_key"),
            decisioning_api_key_env: val_str("decisioning_api_key_env"),
            router_api_key: val_str("router_api_key"),
            routing_hash: routing_fingerprint(&tier_order, &tiers, &criteria),
            tier_order,
            tiers,
            criteria,
            default_tier: val_str("default_tier"),
            wait_ms,
            busy_retry_ms,
            busy_retry_base_ms,
            busy_retry_budget_ms,
            fail_open: v
                .get("fail_open")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            agentic_floor: v
                .get("routing")
                .and_then(|r| r.get("agentic_floor"))
                .and_then(|x| x.as_str())
                .map(ToString::to_string),
            context_floor_tokens: v
                .get("routing")
                .and_then(|r| r.get("context_floor_tokens"))
                .and_then(|x| x.as_u64())
                .unwrap_or(24_000),
            tier_header: v
                .get("routing")
                .and_then(|r| r.get("tier_header"))
                .and_then(|x| x.as_str())
                .unwrap_or("x-cuttle-tier")
                .to_string(),
            direct_local_proxy: v
                .get("direct_local_proxy")
                .and_then(|x| x.as_bool())
                .unwrap_or(true),
            queue_timeout_ms: v
                .get("queue_timeout_ms")
                .and_then(|x| x.as_u64())
                .unwrap_or(120_000),
            upstream_request_timeout_ms: v
                .get("upstream_request_timeout_ms")
                .and_then(|x| x.as_u64())
                .unwrap_or(300_000),
            upstream_idle_timeout_ms: v
                .get("upstream_idle_timeout_ms")
                .and_then(|x| x.as_u64())
                .unwrap_or(60_000),
            model_nodes,
            contexts,
            model_hosts: v
                .get("model_hosts")
                .and_then(|x| x.as_object())
                .map(|obj| {
                    obj.iter()
                        .map(|(k, val)| {
                            let hosts = val
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|h| h.as_str().map(ToString::to_string))
                                        .collect()
                                })
                                .unwrap_or_default();
                            (k.clone(), hosts)
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Default)]
struct Counters {
    requests_total: u64,
    auto_routed: u64,
    passthrough: u64,
    pool_routed: u64,
    direct_local: u64,
    preflight_ensure: u64,
    preflight_skip: u64,
    guard_refusals: u64,
    fallbacks_used: u64,
}

#[derive(Debug, Default, Clone)]
struct DecisioningHealth {
    last_engine: Option<String>,
    state: Option<String>,
    down_since: Option<Instant>,
    last_probe: Option<Instant>,
}

/// Issue #127: fixed-work comparison that does not short-circuit, so key
/// checks do not leak how much of the presented key was correct.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: usize = a.len() ^ b.len();
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// Issue #127: whether a request may proceed past the API-key gate.
///
/// - Key configured: the exact `x-api-key` value is required, loopback
///   peers included.
/// - No key configured: loopback peers keep today's behavior; remote peers
///   are refused (fail closed).
fn auth_decision(configured_key: &str, presented: Option<&str>, peer_is_loopback: bool) -> bool {
    if configured_key.is_empty() {
        return peer_is_loopback;
    }
    presented.is_some_and(|p| constant_time_eq(p.as_bytes(), configured_key.as_bytes()))
}

/// Issue #127: gate every router endpoint on the master API key.
///
/// `/healthz` stays open for liveness probes. The key is read from the live
/// config on every request so a `/reload` can rotate it; the key value is
/// never logged.
async fn api_key_auth(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
    router: Arc<RouterService>,
) -> Response {
    if req.uri().path() == "/healthz" {
        return next.run(req).await;
    }
    let peer_is_loopback = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip().is_loopback())
        // No peer address recorded (app served without ConnectInfo): fail closed.
        .unwrap_or(false);
    let presented = req.headers().get("x-api-key").and_then(|v| v.to_str().ok());
    let configured = router.config.read().await.router_api_key.clone();
    if auth_decision(&configured, presented, peer_is_loopback) {
        if !configured.is_empty() {
            req.headers_mut().remove("x-api-key");
        }
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

/// Build the router app with the issue #127 API-key gate applied to every
/// route (all endpoints except `/healthz`).
pub fn create_app(
    config: Value,
    litellm_url: impl Into<String>,
    port: u16,
    site_path: Option<PathBuf>,
) -> (axum::Router, Arc<RouterService>) {
    let (app, router) = handlers::create_app(config, litellm_url, port, site_path.clone());
    if let Some(path) = site_path {
        let _ = router.controller_site.set(path);
    }
    let gate_router = Arc::clone(&router);
    let app = app.layer(axum::middleware::from_fn(move |req, next| {
        let gate_router = Arc::clone(&gate_router);
        async move { api_key_auth(req, next, gate_router).await }
    }));
    (app, router)
}

/// Serve the router. Supersedes `handlers::run_router` (issue #127): the app
/// is served with `ConnectInfo` so the API-key gate can identify the peer
/// address and fail closed on unauthenticated remote clients.
pub async fn run_router(
    config: Value,
    litellm_url: &str,
    host: &str,
    port: u16,
    site_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    let (app, router) = create_app(config, litellm_url, port, site_path);
    let sched_router = Arc::clone(&router);
    tokio::spawn(async move {
        loop {
            let ctrl_url = sched_router.config.read().await.controller_url.clone();
            sched_router
                .scheduler
                .refresh_from_controller(&sched_router.api_client, &ctrl_url)
                .await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}")).await?;
    println!("cuttle router on {host}:{port} → {litellm_url}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(crate::daemon::shutdown_signal())
    .await?;
    Ok(())
}

fn extract_json_object(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Some(v);
        }
    }
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim())
        .and_then(|s| s.strip_suffix("```"))
        .map(|s| s.trim())
        .unwrap_or(trimmed);
    if let Ok(v) = serde_json::from_str::<Value>(unfenced) {
        if v.is_object() {
            return Some(v);
        }
    }
    let start = unfenced.find('{')?;
    let end = unfenced.rfind('}')?;
    if end > start {
        if let Ok(v) = serde_json::from_str::<Value>(&unfenced[start..=end]) {
            if v.is_object() {
                return Some(v);
            }
        }
    }
    None
}

pub struct RouterService {
    controller_site: std::sync::OnceLock<PathBuf>,
    pub config: RwLock<RouterConfig>,
    pub litellm_url: String,
    pub port: u16,
    api_client: reqwest::Client,
    proxy_client: reqwest::Client,
    counters: Mutex<Counters>,
    preflight_latencies: Mutex<Vec<f64>>,
    decisioning_health: Mutex<DecisioningHealth>,
    pub decision_log_path: PathBuf,
    pub telemetry: Arc<TelemetryStore>,
    /// Issue #40: sticky tier store (24h TTL, LRU-bounded). Cleared on reload
    /// when the tier/criteria hash changes.
    pub sticky: StickyTiers,
    /// Session-sticky host affinity: `(session_key, model) -> (host, last_seen)`.
    host_affinity: Mutex<HashMap<(String, String), (String, Instant)>>,
    /// Per-model serialization lock held across `/ensure` + `begin_stream` so
    /// simultaneous wave launches observe each other's reserved host slots
    /// instead of thundering-herding a `max_parallel: 1` host.
    ensure_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Issue #132: shared busy-retry sleep budget across all concurrent
    /// `/ensure` guards in this router.
    busy_retry_budget: BusyRetryBudget,
    /// Deterministic physics-ETC lease scheduler for virtual capability pools.
    pub scheduler: Arc<ClusterScheduler>,
}

const HOST_AFFINITY_TTL: Duration = Duration::from_secs(30 * 60);
const HOST_AFFINITY_CAP: usize = 512;

/// Issue #132: a single upstream `Retry-After` hint must never park a guard
/// longer than this, however long the busy streak is.
const RETRY_AFTER_CAP_MS: u64 = 5_000;

/// Issue #132: exponential busy-retry backoff — `base * 2^attempt` capped at
/// `cap_ms`, with full jitter so parallel callers do not retry in lockstep:
/// the sleep lands in `[delay / 2, delay]` (`jitter` selects the offset).
fn busy_backoff_ms(attempt: u32, base_ms: u64, cap_ms: u64, jitter: u64) -> u64 {
    let delay = base_ms.saturating_mul(1u64 << attempt.min(16)).min(cap_ms.max(1));
    let floor = delay / 2;
    floor + jitter % (delay - floor + 1)
}

/// Issue #132: parse a `Retry-After: <seconds>` header (delta-seconds form
/// only; HTTP-date and unparseable values fall back to the backoff), capped
/// so one bad upstream hint cannot park the guard forever.
fn parse_retry_after_ms(value: &str, cap_ms: u64) -> Option<u64> {
    let secs: u64 = value.trim().parse().ok()?;
    Some(secs.saturating_mul(1000).min(cap_ms))
}

/// Issue #132: wall-clock nanos as the jitter seed — good enough to spread
/// parallel retries without a RNG dependency.
fn busy_jitter() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Issue #132: cluster-wide throttle on busy-retry sleeps. Every guard
/// reserves sleep milliseconds from a shared one-second window budget so
/// parallel callers cannot pile onto a busy host beyond the budget together.
#[derive(Default)]
struct BusyRetryBudget {
    inner: Mutex<BusyRetryBudgetState>,
}

#[derive(Default)]
struct BusyRetryBudgetState {
    window_start: Option<Instant>,
    used_ms: u64,
}

impl BusyRetryBudget {
    /// Reserve up to `want_ms` of the `limit_ms` per-second window budget,
    /// returning the granted amount (possibly less than `want_ms`) or `None`
    /// when the window is exhausted — the caller then refuses instead of
    /// sleeping.
    fn try_reserve(&self, limit_ms: u64, want_ms: u64) -> Option<u64> {
        if want_ms == 0 {
            return Some(0);
        }
        let mut st = self.inner.lock().unwrap();
        match st.window_start {
            Some(at) if at.elapsed() >= Duration::from_secs(1) => {
                st.window_start = Some(Instant::now());
                st.used_ms = 0;
            }
            None => st.window_start = Some(Instant::now()),
            Some(_) => {}
        }
        let granted = want_ms.min(limit_ms.saturating_sub(st.used_ms));
        if granted == 0 {
            return None;
        }
        st.used_ms += granted;
        Some(granted)
    }
}

#[derive(Debug, Clone, Default)]
struct EnsureOutcome {
    model: Option<String>,
    host: Option<String>,
    backend: Option<String>,
}

impl EnsureOutcome {
    fn parse(payload: &Value, expected: &str) -> Result<Self, &'static str> {
        let outcome = Self {
            model: payload["model"].as_str().map(str::to_owned),
            host: payload["host"].as_str().map(str::to_owned),
            backend: payload["backend"].as_str().map(str::to_owned),
        };
        if outcome.model.as_deref().is_some_and(|name| name != expected) {
            return Err("controller approved a different model");
        }
        Ok(outcome)
    }
}

impl RouterService {
    pub fn new(config: Value, litellm_url: impl Into<String>, port: u16) -> Self {
        Self::with_options(
            config,
            litellm_url,
            port,
            Arc::new(TelemetryStore::new_default()),
            None,
        )
    }

    pub fn with_telemetry(
        config: Value,
        litellm_url: impl Into<String>,
        port: u16,
        telemetry: Arc<TelemetryStore>,
    ) -> Self {
        Self::with_options(config, litellm_url, port, telemetry, None)
    }

    pub fn with_sticky_path(
        config: Value,
        litellm_url: impl Into<String>,
        port: u16,
        sticky_path: Option<PathBuf>,
    ) -> Self {
        Self::with_options(
            config,
            litellm_url,
            port,
            Arc::new(TelemetryStore::new_default()),
            sticky_path,
        )
    }

    pub fn with_options(
        config: Value,
        litellm_url: impl Into<String>,
        port: u16,
        telemetry: Arc<TelemetryStore>,
        sticky_path: Option<PathBuf>,
    ) -> Self {
        let api_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("api_client");
        // No total request timeout for long-running streaming LLM generations!
        let proxy_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("proxy_client");
        let log_path = std::env::var("CUTTLE_DECISION_LOG")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp/cuttle-decisions.jsonl"));

        Self {
            config: RwLock::new(RouterConfig::from_value(&config)),
            controller_site: std::sync::OnceLock::new(),
            litellm_url: litellm_url.into().trim_end_matches('/').to_string(),
            port,
            api_client,
            proxy_client,
            counters: Mutex::new(Counters::default()),
            preflight_latencies: Mutex::new(Vec::new()),
            decisioning_health: Mutex::new(DecisioningHealth::default()),
            sticky: StickyTiers::with_persistence(
                Duration::from_secs(86_400),
                2048,
                sticky_path,
            ),
            decision_log_path: log_path,
            telemetry,
            host_affinity: Mutex::new(HashMap::new()),
            ensure_locks: Mutex::new(HashMap::new()),
            busy_retry_budget: BusyRetryBudget::default(),
            scheduler: Arc::new(ClusterScheduler::from_router_config(&config)),
        }
    }

    pub async fn apply_config(&self, config: Value) {
        self.scheduler.reload(&config);
        let next = RouterConfig::from_value(&config);
        let mut guard = self.config.write().await;
        let routing_changed = guard.routing_hash != next.routing_hash
            || guard.evaluator != next.evaluator
            || guard.decisioning_model != next.decisioning_model
            || guard.decisioning_url != next.decisioning_url
            || guard.decision_method != next.decision_method;
        *guard = next;
        *self.decisioning_health.lock().unwrap() = DecisioningHealth::default();
        // Clear before releasing the write lock so a request that observes the
        // new config cannot still read the previous generation of sticky tiers.
        if routing_changed {
            self.sticky.clear();
        }
    }

    pub async fn decisioning_key(&self) -> String {
        let cfg = self.config.read().await;
        if !cfg.decisioning_api_key.is_empty() {
            return cfg.decisioning_api_key.clone();
        }
        if !cfg.decisioning_api_key_env.is_empty() {
            return std::env::var(&cfg.decisioning_api_key_env).unwrap_or_default();
        }
        String::new()
    }

    pub async fn set_decisioning_credentials(&self, api_key: String, api_key_env: String) {
        let mut cfg = self.config.write().await;
        cfg.decisioning_api_key = api_key;
        cfg.decisioning_api_key_env = api_key_env;
    }

    fn heuristic(cfg: &RouterConfig, prompt: &str) -> String {
        let text = prompt.to_lowercase();
        let words = text.split_whitespace().count();
        let live: Vec<&String> = cfg
            .tier_order
            .iter()
            .filter(|t| cfg.tiers.get(*t).is_some_and(|m| !m.is_empty()))
            .collect();
        if HEAVY_KEYWORDS.iter().any(|k| text.contains(k)) || words > 120 {
            for name in ["extreme", "heavy"] {
                if live.iter().any(|t| t.as_str() == name) {
                    return name.to_string();
                }
            }
            return live
                .last()
                .map(|s| (*s).clone())
                .unwrap_or_else(|| cfg.default_tier.clone());
        }
        if words <= 5 {
            return live
                .first()
                .map(|s| (*s).clone())
                .unwrap_or_else(|| cfg.default_tier.clone());
        }
        cfg.default_tier.clone()
    }

    async fn classify_structured(&self, cfg: &RouterConfig, prompt: &str) -> Option<(String, f64)> {
        let instruction = build_classifier_instruction(cfg);
        let snippet = classify::bounded_context(prompt, 6000);
        let native = cfg.decision_method == "decisions";
        let model_id = &cfg.evaluator.as_ref()?.model_id;
        let endpoint = if native { "decisions" } else { "chat/completions" };
        let url = format!("{}/{endpoint}", cfg.decisioning_url);
        let key = self.decisioning_key().await;

        let mut req = self
            .api_client
            .post(&url)
            .timeout(Duration::from_secs(12))
            .json(&json!({
                "model": model_id,
                "messages": [{
                    "role": "user",
                    "content": format!("{instruction}\n\nUser request: {snippet}"),
                }],
                "response_format": {"type": "json_object"},
                "chat_template_kwargs": {"enable_thinking": false},
                "max_tokens": 60,
                "temperature": 0,
            }));
        if !key.is_empty() {
            req = req.header("Authorization", format!("Bearer {key}"));
        }

        if native {
            let choices: Vec<_> = cfg.tier_order.iter().map(|t| json!({"value":t,"description":cfg.criteria.get(t)})).collect();
            req = req.json(&json!({"model":model_id,"input":snippet,
                "questions":[{"type":"choice","name":"tier","instructions":instruction,"choices":choices}]}));
        }
        let mark_down = || {
            let mut h = self.decisioning_health.lock().unwrap();
            h.state = Some("down".to_string());
            if h.down_since.is_none() {
                h.down_since = Some(Instant::now());
            }
        };
        let mark_up = || {
            let mut h = self.decisioning_health.lock().unwrap();
            h.state = Some("up".to_string());
            h.down_since = None;
        };

        let resp = match req.send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(_) | Err(_) => {
                mark_down();
                return None;
            }
        };
        let data: Value = match resp.json().await {
            Ok(d) => d,
            Err(_) => {
                mark_down();
                return None;
            }
        };
        if native {
            let answer = &data["answers"][0];
            if let Some(tier) = answer["choice"].as_str().filter(|t| cfg.criteria.contains_key(*t)) {
                mark_up();
                return Some((tier.to_owned(), answer["confidence"].as_f64().unwrap_or(0.5).clamp(0.,1.)));
            }
            mark_down();
            return None;
        }
        let content = data
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|s| s.as_str())
            .unwrap_or("");
        let parsed: Value = match extract_json_object(content) {
            Some(p) => p,
            None => {
                mark_down();
                return None;
            }
        };
        let tier = parsed
            .get("tier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let confidence = parsed
            .get("confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.7);
        if cfg.criteria.contains_key(&tier) {
            mark_up();
            return Some((tier, confidence));
        }
        for name in cfg.criteria.keys() {
            if tier.contains(name.as_str()) {
                mark_up();
                return Some((name.clone(), confidence));
            }
        }
        mark_down();
        None
    }

    /// Issue #40: classify with an explicit `x-cuttle-tier` header override.
    /// The header wins when it names a configured tier; unknown values are
    /// ignored and the request classifies normally.
    pub async fn classify_for_with_header(
        &self,
        messages: &[Value],
        header_tier: Option<&str>,
    ) -> ClassifyHit {
        self.classify_for_request(messages, false, header_tier).await
    }

    /// Issue #40: classify a whole conversation, honoring an explicit tier
    /// header and agentic/context floors (including top-level `tools`).
    /// Issue #88: a sticky cache hit rides the conversation tier at zero
    /// round-trips; the decisioning model is only called on conversation
    /// start or after a classification failure.
    pub async fn classify_for_request(
        &self,
        messages: &[Value],
        has_body_tools: bool,
        header_tier: Option<&str>,
    ) -> ClassifyHit {
        let cfg = self.config.read().await.clone();
        if let Some(h) = header_tier {
            if cfg.tier_order.iter().any(|t| t == h) {
                return ClassifyHit {
                    tier: h.to_string(),
                    reason: "header".to_string(),
                };
            }
        }
        self.classify_with_cfg(&cfg, messages, has_body_tools).await
    }

    /// Issue #40 / #88: classify a whole conversation. Any turn whose
    /// conversation already has a sticky tier reuses it without contacting the
    /// decisioning model; a conversation with no (unexpired, non-failed) entry
    /// classifies the bounded transcript and stores the result.
    pub async fn classify_for(&self, messages: &[Value]) -> ClassifyHit {
        let cfg = self.config.read().await.clone();
        self.classify_with_cfg(&cfg, messages, false).await
    }

    async fn classify_with_cfg(
        &self,
        cfg: &RouterConfig,
        messages: &[Value],
        has_body_tools: bool,
    ) -> ClassifyHit {
        let key = sticky_key(messages);
        let prompt_key = session_prompt_key(messages);
        let need_tokens = estimate_tokens(
            &messages
                .iter()
                .map(|m| message_text(m.get("content")))
                .collect::<Vec<String>>()
                .join("\n"),
        ) as usize;
        let has_tools = has_body_tools
            || messages.iter().any(|m| {
                m.get("tool_calls")
                    .and_then(|v| v.as_array())
                    .is_some_and(|a| !a.is_empty())
                    || m.get("content")
                        .and_then(|v| v.as_array())
                        .is_some_and(|parts| {
                            parts.iter().any(|p| {
                                p.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                            })
                        })
            });

        // Issue #88: ANY cache hit rides the conversation tier at zero
        // round-trips — the decisioning model is only called on conversation
        // start or after a classification failure. Floors still apply on the
        // ride path (stub continuations included).
        let last_user = messages
            .iter()
            .rev()
            .find(|m| msg_role(m) == Some("user"))
            .map(|m| message_text(m.get("content")))
            .unwrap_or_default();
        let cached_sticky = self
            .sticky
            .get(&key)
            .or_else(|| prompt_key.as_deref().and_then(|pk| self.sticky.get(pk)));
        if let Some((stored, hhmm)) = cached_sticky {
            let (tier, floor_reason) = apply_floors(cfg, need_tokens, has_tools, stored);
            if let Some(r) = floor_reason {
                self.sticky.set(key.clone(), tier.clone());
                if let Some(pk) = prompt_key.clone() {
                    self.sticky.set(pk, tier.clone());
                }
                return ClassifyHit {
                    tier,
                    reason: format!("sticky, first set {hhmm} ({r})"),
                };
            }
            return ClassifyHit {
                tier,
                reason: format!("sticky, first set {hhmm}"),
            };
        }

        let transcript = build_session_classify_context(messages);
        let (tier, _conf, classify_failed) = self.classify_tracked(&transcript).await;

        // If a continuation nudge ("ok", "go ahead", ...) missed sticky cache
        // (e.g. cold cache across machines) in a substantial existing session,
        // avoid downgrading below default_tier based on the short last turn.
        let user_turns = messages
            .iter()
            .filter(|m| msg_role(m) == Some("user"))
            .count();
        let has_prior_asst = messages
            .iter()
            .any(|m| msg_role(m) == Some("assistant"));
        let prior_chars: usize = messages
            .iter()
            .filter(|m| msg_role(m) != Some("system"))
            .map(|m| message_text(m.get("content")).chars().count())
            .sum();
        let mut evaluated_tier = tier;
        let mut stub_floor_applied = false;
        if is_stub_message(&last_user)
            && (has_prior_asst || user_turns > 1)
            && (prior_chars > 200 || user_turns > 2)
            && tier_rank(cfg, &evaluated_tier) < tier_rank(cfg, &cfg.default_tier)
        {
            evaluated_tier = cfg.default_tier.clone();
            stub_floor_applied = true;
        }

        // Floors only raise, never lower; persist the post-floor tier in
        // sticky — but never a failed classification: a heuristic fallback
        // must not poison the session, so the next turn retries (issue #88).
        let (final_tier, reason) = apply_floors(cfg, need_tokens, has_tools, evaluated_tier);
        if !classify_failed {
            self.sticky.set(key, final_tier.clone());
            if let Some(pk) = prompt_key {
                self.sticky.set(pk, final_tier.clone());
            }
        }
        ClassifyHit {
            tier: final_tier,
            reason: match reason {
                _ if classify_failed => "heuristic fallback".to_string(),
                Some(r) => format!("classified ({r})"),
                None if stub_floor_applied => "classified (continuation session floor)".to_string(),
                None => "classified".to_string(),
            },
        }
    }

    pub async fn classify(&self, prompt: &str) -> (String, f64) {
        let (tier, confidence, _) = self.classify_tracked(prompt).await;
        (tier, confidence)
    }

    /// Issue #88: like [`classify`], but the third element reports whether the
    /// decisioning model was configured and the structured classification
    /// failed (down, evicted, or unparseable). In that case the returned tier
    /// is only a heuristic fallback and must not be cached as a real
    /// classification.
    async fn classify_tracked(&self, prompt: &str) -> (String, f64, bool) {
        let cfg = self.config.read().await.clone();
        let record = |engine: &str| {
            self.decisioning_health.lock().unwrap().last_engine = Some(engine.to_owned());
        };
        // Local-only mode: a cloud classifier would leak the prompt, which is
        // exactly what the mode forbids. Degrade to the heuristic.
        if cfg.decision_method == "heuristic" || (!crate::render::host_is_local(&cfg.decisioning_url)) {
            record("heuristic");
            return (Self::heuristic(&cfg, prompt), 0.5, false);
        }
        if !cfg.decisioning_url.is_empty() && !cfg.decisioning_model.is_empty() {
            // Issue #29: never load an unloaded classifier over a tight or actively
            // serving host (e.g. solo GLM-5.3) where doing so could trigger eviction.
            if self.decisioning_fits_without_eviction(&cfg).await {
                if let Some(hit) = self.classify_structured(&cfg, prompt).await {
                    record(&cfg.decisioning_model);
                    return (hit.0, hit.1, false);
                }
            }
            record("heuristic");
            return (Self::heuristic(&cfg, prompt), 0.5, true);
        }
        record("heuristic");
        (Self::heuristic(&cfg, prompt), 0.5, false)
    }

    /// Review ambiguous swarm choices once, without affecting normal chat routing.
    async fn swarm_tier(&self, prompt: &str, floor: &str) -> &'static str {
        let (tier, confidence, failed) = self.classify_tracked(prompt).await;
        let uncertain = confidence < 0.8;
        let mut review = None;
        if !failed && uncertain {
            let cfg = self.config.read().await.clone();
            if cfg.decision_method != "heuristic"
                && !cfg.decisioning_model.is_empty()
                && crate::render::host_is_local(&cfg.decisioning_url)
                && self.decisioning_fits_without_eviction(&cfg).await
            {
                let question = format!(
                    "Independently assess the requested action. Reserve trivial for direct extraction, formatting or simple facts. Code execution, changes and multi-step calculations require at least normal. Classify the request below.\n{prompt}"
                );
                review = self.classify_structured(&cfg, &question).await;
            }
        }
        let effective = if failed || (uncertain && review.as_ref().is_none_or(|(_, score)| *score < 0.8)) {
            "normal"
        } else {
            floor
        };
        crate::modes::reviewed_tier(&tier, review.as_ref().map(|(t, _)| t.as_str()), effective)
    }

    async fn decisioning_fits_without_eviction(&self, cfg: &RouterConfig) -> bool {
        let Some(target) = &cfg.evaluator else { return false };
        let url = format!("{}/state", cfg.controller_url.trim_end_matches('/'));
        let Ok(response) = self.api_client.get(url)
            .query(&[("backend", &target.backend)])
            .timeout(Duration::from_millis(400)).send().await
        else { return false };
        response.status().is_success()
            && response.json::<Value>().await.is_ok_and(|state| target.fits(&state))
    }

    pub async fn decisioning_status(&self) -> String {
        let (dec_url, dec_model) = {
            let cfg = self.config.read().await;
            (cfg.decisioning_url.clone(), cfg.decisioning_model.clone())
        };
        if dec_url.is_empty() || dec_model.is_empty() {
            return "heuristic".to_string();
        }
        let should_probe = {
            let mut h = self.decisioning_health.lock().unwrap();
            if h.state.as_deref() != Some("down") {
                return "up".to_string();
            }
            let due = h
                .last_probe
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(15));
            if due {
                h.last_probe = Some(Instant::now());
            }
            due
        };

        if should_probe {
            let key = self.decisioning_key().await;
            let url = format!("{}/models", dec_url.trim_end_matches('/'));
            let mut req = self.api_client.get(&url).timeout(Duration::from_secs(2));
            if !key.is_empty() {
                req = req.header("Authorization", format!("Bearer {key}"));
            }
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    if let Ok(data) = resp.json::<Value>().await {
                        let matched = data
                            .get("data")
                            .and_then(|v| v.as_array())
                            .is_some_and(|items| !items.is_empty());
                        if matched {
                            let mut h = self.decisioning_health.lock().unwrap();
                            h.state = Some("up".to_string());
                            h.down_since = None;
                            return "up".to_string();
                        }
                    }
                }
            }
        }
        "down (heuristic fallback)".to_string()
    }

    pub async fn wait_for(&self, model: &str) -> u64 {
        let cfg = self.config.read().await;
        Self::wait_for_cfg(&cfg, model)
    }

    fn wait_for_cfg(cfg: &RouterConfig, model: &str) -> u64 {
        if let Some(&w) = cfg.wait_ms.get(model) {
            return w;
        }
        for tier in &cfg.tier_order {
            if cfg
                .tiers
                .get(tier)
                .is_some_and(|members| members.iter().any(|m| m == model))
            {
                if let Some(&w) = cfg.wait_ms.get(tier) {
                    return w;
                }
            }
        }
        cfg.wait_ms.get("default").copied().unwrap_or(5000)
    }

    /// The deployment name to forward for `model` so litellm serves from the
    /// host the guard approved. Multi-host models use `model@host`; the first
    /// host is the plain name.
    fn pinned_name(cfg: &RouterConfig, model: &str, host: Option<&str>) -> String {
        let Some(host) = host else {
            return model.to_string();
        };
        let multi = cfg
            .model_hosts
            .get(model)
            .map(|hosts| hosts.len() > 1)
            .unwrap_or(false);
        if multi && cfg.model_hosts[model].first().map(String::as_str) != Some(host) {
            format!("{model}@{host}")
        } else {
            model.to_string()
        }
    }

    fn host_inflight_query(telemetry: &TelemetryStore) -> Option<String> {
        let mut parts: Vec<String> = telemetry
            .active_by_node()
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(host, n)| format!("{host}={n}"))
            .collect();
        if parts.is_empty() {
            return None;
        }
        parts.sort();
        Some(parts.join(","))
    }

    async fn preflight(
        &self,
        cfg: &RouterConfig,
        model: &str,
        dry_run: bool,
        preferred_host: Option<&str>,
    ) -> (bool, String, EnsureOutcome) {
        let in_tiers = cfg
            .tiers
            .values()
            .any(|members| members.iter().any(|m| m == model));
        if !in_tiers {
            return (true, "not_in_tiers".to_string(), EnsureOutcome::default());
        }
        let wait = Self::wait_for_cfg(cfg, model);
        if wait == 0 && !dry_run {
            self.counters.lock().unwrap().preflight_skip += 1;
            return (true, "skip".to_string(), EnsureOutcome::default());
        }
        let start = Instant::now();
        let timeout_s = ((wait as f64 / 1000.0).max(2.0)) + 2.0;
        let url = format!("{}/ensure", cfg.controller_url);
        let mut req = crate::credentials::controller(
            self.api_client.post(&url), self.controller_site.get().map(PathBuf::as_path),
        );
        let wait_str = wait.to_string();
        let inflight = Self::host_inflight_query(&self.telemetry);
        if dry_run {
            req = req.query(&[
                ("model", model),
                ("wait_ms", &wait_str),
                ("mode", "check"),
                ("respect_host_cap", "true"),
            ]);
        } else {
            req = req.query(&[
                ("model", model),
                ("wait_ms", &wait_str),
                ("respect_host_cap", "true"),
            ]);
        }
        if let Some(inflight) = inflight.as_deref() {
            req = req.query(&[("inflight", inflight)]);
        }
        if let Some(pref) = preferred_host.filter(|h| !h.is_empty()) {
            req = req.query(&[("preferred_host", pref)]);
        }
        let resp = req
            .timeout(Duration::from_secs_f64(timeout_s))
            .send()
            .await;

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        {
            let mut lats = self.preflight_latencies.lock().unwrap();
            lats.push(elapsed_ms);
            if lats.len() > 100 {
                lats.remove(0);
            }
        }

        match resp {
            Ok(r) if matches!(r.status(), StatusCode::OK | StatusCode::ACCEPTED) => {
                let reason = if r.status() == StatusCode::OK {
                    self.counters.lock().unwrap().preflight_ensure += 1;
                    "loaded"
                } else {
                    "loading"
                };
                let payload = r.json::<Value>().await.unwrap_or(Value::Null);
                match EnsureOutcome::parse(&payload, model) {
                    Ok(approved) => (true, reason.to_owned(), approved),
                    Err(error) => (false, error.to_owned(), EnsureOutcome::default()),
                }
            }
            Ok(r) => {
                // Issue #23: a busy 409 is named `busy` so route/skip reasons
                // read as causes, not status codes.
                let reason = if r.status() == reqwest::StatusCode::CONFLICT {
                    let payload = r.json::<Value>().await.unwrap_or(Value::Null);
                    if ensure_refusal_is_busy(&payload) {
                        "busy".to_string()
                    } else {
                        "refused".to_string()
                    }
                } else {
                    format!("status_{}", r.status().as_u16())
                };
                (false, reason, EnsureOutcome::default())
            }
            Err(_) => {
                if cfg.fail_open {
                    (true, "fail_open".to_string(), EnsureOutcome::default())
                } else {
                    (false, "controller_unreachable".to_string(), EnsureOutcome::default())
                }
            }
        }
    }

    /// Memory guard for explicitly requested local models: a request that
    /// names a model goes through the same controller `ensure` the auto path
    /// uses, so a second window cannot evict a serving model mid-stream.
    /// Returns the refusal response when the guard blocks the request.
    ///
    /// Issue #16: a busy 409 (stream draining) is transient — the guard
    /// waits it out within `cfg.busy_retry_ms` (default 1500; 0 disables)
    /// instead of refusing outright. Issue #132: the waits are exponential
    /// backoff (2^attempt from `cfg.busy_retry_base_ms`) with jitter, an
    /// upstream `Retry-After` header wins when present, and every sleep is
    /// reserved from the shared `busy_retry_budget` so parallel callers
    /// cannot exceed the retry budget together (refuse once it is spent).
    /// Non-busy refusals and other 4xx/5xx are returned unchanged. The `cfg`
    /// snapshot is owned by the caller, so no config lock is held across the
    /// retry sleeps (issue #82 pattern).
    fn ensure_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.ensure_locks.lock().unwrap();
        Arc::clone(
            map.entry(key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn preferred_host(&self, session_key: &str, model: &str) -> Option<String> {
        let mut map = self.host_affinity.lock().unwrap();
        let key = (session_key.to_string(), model.to_string());
        if let Some((host, at)) = map.get(&key) {
            if at.elapsed() < HOST_AFFINITY_TTL {
                return Some(host.clone());
            }
            map.remove(&key);
        }
        None
    }

    fn remember_host(&self, session_key: &str, model: &str, host: &str) {
        let mut map = self.host_affinity.lock().unwrap();
        let now = Instant::now();
        map.insert(
            (session_key.to_string(), model.to_string()),
            (host.to_string(), now),
        );
        if map.len() > HOST_AFFINITY_CAP {
            map.retain(|_, (_, at)| at.elapsed() < HOST_AFFINITY_TTL);
            if map.len() > HOST_AFFINITY_CAP {
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                }
            }
        }
    }

    async fn guard_explicit(
        &self,
        cfg: &RouterConfig,
        model: &str,
        preferred_host: Option<&str>,
    ) -> Result<EnsureOutcome, Response> {
        self.guard_placement(cfg, model, preferred_host, None).await
    }

    async fn guard_placement(
        &self,
        cfg: &RouterConfig,
        model: &str,
        preferred_host: Option<&str>,
        required_host: Option<&str>,
    ) -> Result<EnsureOutcome, Response> {
        let in_tiers = cfg
            .tiers
            .values()
            .any(|members| members.iter().any(|m| m == model));
        if !in_tiers && !self.scheduler.has_placements_for(model) {
            return Ok(EnsureOutcome::default());
        }
        let wait = Self::wait_for_cfg(cfg, model);
        if wait == 0 && required_host.is_none() {
            self.counters.lock().unwrap().preflight_skip += 1;
            return Ok(EnsureOutcome::default());
        }
        let timeout_s = ((wait as f64 / 1000.0).max(2.0)) + 2.0;
        let url = format!("{}/ensure", cfg.controller_url);
        let wait_str = wait.to_string();
        let inflight = Self::host_inflight_query(&self.telemetry);
        let build_req = || {
            let mut req = self.api_client.post(&url).query(&[
                ("model", model),
                ("wait_ms", &wait_str),
            ]);
            if let Some(inflight) = inflight.as_deref() {
                req = req.query(&[("inflight", inflight)]);
            }
            if let Some(host) = required_host {
                req = req.query(&[("required_host", host)]);
            }
            if let Some(pref) = preferred_host.filter(|h| !h.is_empty()) {
                req = req.query(&[("preferred_host", pref)]);
            }
            crate::credentials::controller(req, self.controller_site.get().map(PathBuf::as_path))
                .timeout(Duration::from_secs_f64(timeout_s))
        };
        let refuse = |status: reqwest::StatusCode, payload: Value| {
            Err((
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::CONFLICT),
                Json(with_refusal_reason(payload)),
            )
                .into_response())
        };

        let mut attempt: u32 = 0;
        let mut budget_left = Duration::from_millis(cfg.busy_retry_ms);
        loop {
            let resp = build_req().send().await;
            self.counters.lock().unwrap().preflight_ensure += 1;
            match resp {
                Ok(r) if matches!(r.status(), StatusCode::OK | StatusCode::ACCEPTED) => {
                    let payload = r.json::<Value>().await.unwrap_or(Value::Null);
                    if required_host.is_some() && payload["host"].as_str() != required_host {
                        return refuse(StatusCode::CONFLICT, json!({"error":{
                            "message":"Controller did not approve the requested host"
                        }}));
                    }
                    return EnsureOutcome::parse(&payload, model).map_err(|reason| {
                        (StatusCode::CONFLICT, Json(json!({"error":{"message":reason}}))).into_response()
                    });
                }
                Ok(r) if r.status() == reqwest::StatusCode::CONFLICT && budget_left > Duration::ZERO => {
                    let status = r.status();
                    let retry_after = r
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|h| h.to_str().ok())
                        .and_then(|h| parse_retry_after_ms(h, RETRY_AFTER_CAP_MS));
                    let payload = r.json::<Value>().await.unwrap_or(Value::Null);
                    if ensure_refusal_is_busy(&payload) {
                        // Issue #132: honor the upstream Retry-After when it
                        // sent one, else exponential backoff with jitter;
                        // both are capped by the remaining per-request budget
                        // and by the shared cluster-wide retry budget.
                        let want_ms = retry_after.unwrap_or_else(|| {
                            busy_backoff_ms(
                                attempt,
                                cfg.busy_retry_base_ms,
                                cfg.busy_retry_ms,
                                busy_jitter(),
                            )
                        });
                        let want_ms = want_ms.min(budget_left.as_millis() as u64);
                        if want_ms == 0 {
                            return refuse(status, payload);
                        }
                        let nap_ms =
                            match self.busy_retry_budget.try_reserve(cfg.busy_retry_budget_ms, want_ms) {
                                Some(ms) => ms,
                                None => return refuse(status, payload),
                            };
                        budget_left = budget_left.saturating_sub(Duration::from_millis(nap_ms));
                        tokio::time::sleep(Duration::from_millis(nap_ms)).await;
                        attempt += 1;
                        continue;
                    }
                    return refuse(status, payload);
                }
                Ok(r) => {
                    let status = r.status();
                    let payload = r.json::<Value>().await.unwrap_or_else(|_| {
                        json!({ "error": { "message": format!("controller refused {model}") } })
                    });
                    return refuse(status, payload);
                }
                Err(_) if cfg.fail_open && required_host.is_none() => return Ok(EnsureOutcome::default()),
                Err(_) => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({
                            "error": {
                                "message": format!(
                                    "controller unreachable; cannot verify {model} fits memory"
                                ),
                                "type": "guard_unreachable",
                            }
                        })),
                    )
                        .into_response())
                }
            }
        }
    }

    pub async fn pick_model(&self, tier: &str) -> Option<String> {
        self.pick_model_fit(tier, 0).await
    }

    /// Pick a model for the tier that can actually hold `need_tokens`.
    pub async fn pick_model_fit(&self, tier: &str, need_tokens: u64) -> Option<String> {
        self.pick_model_fit_with_host(tier, need_tokens)
            .await
            .map(|(model, _)| model)
    }

    /// Pick a model and the host the controller approved for it.
    pub async fn pick_model_fit_with_host(
        &self,
        tier: &str,
        need_tokens: u64,
    ) -> Option<(String, Option<String>)> {
        self.pick_model_fit_with_host_mode(tier, need_tokens, false)
            .await
    }

    pub async fn pick_model_fit_with_host_mode(
        &self,
        tier: &str,
        need_tokens: u64,
        dry_run: bool,
    ) -> Option<(String, Option<String>)> {
        self.pick_model_fit_with_host_mode_and_skips(tier, need_tokens, dry_run)
            .await
            .0
    }

    /// Issue #23: like [`Self::pick_model_fit_with_host_mode`], but also
    /// reports why each candidate tried before the chosen one was skipped
    /// (model, preflight reason). Candidates filtered out for context fit
    /// never enter the candidate loop, so they are not in this list.
    pub async fn pick_model_fit_with_host_mode_and_skips(
        &self,
        tier: &str,
        need_tokens: u64,
        dry_run: bool,
    ) -> (Option<(String, Option<String>)>, Vec<(String, String)>) {
        let cfg = self.config.read().await.clone();
        let mut skipped = Vec::new();
        let snap = handlers::telemetry_snapshot(&self.telemetry);
        let mut req = ScheduleRequest {
            need_tokens,
            ..Default::default()
        };
        for model in tier_candidates(&cfg, tier, need_tokens) {
            req.explicit_model = Some(model.clone());
            match self
                .auto_preflight(&cfg, &model, &req, &snap, dry_run)
                .await
            {
                Ok(approved) => return (Some((model, approved.host)), skipped),
                Err(reason) => skipped.push((model, reason)),
            }
        }
        (None, skipped)
    }

    pub async fn pick_model_fit_with_host_for_session(
        &self,
        tier: &str,
        need_tokens: u64,
        session_key: Option<&str>,
    ) -> Option<(String, Option<String>)> {
        let req = ScheduleRequest {
            need_tokens,
            session_key: session_key.map(str::to_owned),
            ..Default::default()
        };
        self.reserve_auto(tier, req).await.map(|(m, h, _)| (m, h))
    }

    async fn auto_preflight(
        &self,
        cfg: &RouterConfig,
        model: &str,
        req: &ScheduleRequest,
        snap: &TelemetrySnapshot,
        dry_run: bool,
    ) -> Result<EnsureOutcome, String> {
        let scheduled = self.scheduler.has_placements_for(model);
        let unavailable = || "no_available_worker".to_string();
        let pref = if scheduled {
            Some(
                self.scheduler
                    .available_host(req, snap, None)
                    .ok_or_else(unavailable)?,
            )
        } else {
            req.session_key
                .as_deref()
                .and_then(|k| self.preferred_host(k, model))
        };
        let (ok, reason, mut approved) = self.preflight(cfg, model, dry_run, pref.as_deref()).await;
        if !ok {
            return Err(reason);
        }
        if !scheduled {
            return Ok(approved);
        }
        if approved.host.is_some() && approved.host != pref {
            self.scheduler
                .available_host(req, snap, approved.host.as_deref())
                .ok_or_else(unavailable)?;
        }
        approved.host = approved.host.or(pref);
        Ok(approved)
    }

    async fn reserve_auto(
        &self,
        tier: &str,
        mut req: ScheduleRequest,
    ) -> Option<(String, Option<String>, Option<(crate::router::scheduler::LeaseDecision, LeaseGuard)>)> {
        let cfg = self.config.read().await.clone();
        let snap = handlers::telemetry_snapshot(&self.telemetry);
        for model in tier_candidates(&cfg, tier, req.need_tokens) {
            req.explicit_model = Some(model.clone());
            let Ok(approved) = self.auto_preflight(&cfg, &model, &req, &snap, false).await else {
                continue;
            };
            let host = approved.host;
            let lease = if self.scheduler.has_placements_for(&model) {
                let Some(lease) =
                    self.scheduler
                        .reserve_approved(&req, &snap, host.as_deref(), approved.backend.as_deref(), 0)
                else {
                    continue;
                };
                Some(lease)
            } else {
                None
            };
            if let (Some(k), Some(h)) = (req.session_key.as_deref(), host.as_deref()) {
                self.remember_host(k, &model, h);
            }
            return Some((model, host, lease));
        }
        None
    }

    /// Models whose declared window can hold `need_tokens`, in tier order.
    pub fn models_that_fit(&self, cfg: &RouterConfig, need_tokens: u64) -> Vec<String> {
        let mut out = Vec::new();
        for tier in &cfg.tier_order {
            if let Some(members) = cfg.tiers.get(tier) {
                for model in members {
                    if !out.contains(model) && model_fits(&cfg.contexts, model, need_tokens) {
                        out.push(model.clone());
                    }
                }
            }
        }
        out
    }

    pub fn log_decision(
        &self,
        prompt: &str,
        tier: &str,
        model: &str,
        preflight: &str,
        fallbacks: &[String],
    ) {
        self.log_decision_with_reason(prompt, tier, model, preflight, fallbacks, None)
    }

    /// Issue #40: every auto-route logs the reason it picked its tier.
    pub fn log_decision_with_reason(
        &self,
        prompt: &str,
        tier: &str,
        model: &str,
        preflight: &str,
        fallbacks: &[String],
        reason: Option<&str>,
    ) {
        let mut hasher = Sha256::new();
        hasher.update(prompt.as_bytes());
        let hash_hex = hex::encode(hasher.finalize());
        let prompt_hash = &hash_hex[..16.min(hash_hex.len())];
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut entry = json!({
            "ts": ts,
            "prompt_hash": prompt_hash,
            "tier": tier,
            "model": model,
            "preflight": preflight,
            "fallbacks": fallbacks,
        });
        if let Some(r) = reason {
            entry["reason"] = json!(r);
        }
        // Issue #81: bound the append-only decision log; rotation failure
        // must not break logging, so the result is intentionally dropped.
        let _ = crate::router::telemetry::rotate_log_if_over_cap(
            &self.decision_log_path,
            crate::router::telemetry::log_cap_bytes(),
        );
        if let Ok(mut fh) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.decision_log_path)
        {
            let _ = writeln!(fh, "{entry}");
        }
    }

    /// Issue #39: record a forward that failed before litellm answered
    /// (upstream connect error or pre-forward guard refusal). Same file and
    /// rotation guard as the routing decision log, strictly best-effort:
    /// every failure is ignored so the record can never delay or replace
    /// the error response.
    pub fn log_forward_failure(&self, model: &str, phase: &str, error: &str) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let entry = json!({
            "ts": ts,
            "event": "forward_failed",
            "model": model,
            "phase": phase,
            "error": error,
        });
        // Issue #81: same size bound and same drop-on-rotation-failure rule.
        let _ = crate::router::telemetry::rotate_log_if_over_cap(
            &self.decision_log_path,
            crate::router::telemetry::log_cap_bytes(),
        );
        if let Ok(mut fh) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.decision_log_path)
        {
            let _ = writeln!(fh, "{entry}");
        }
    }


    /// Test/CLI convenience: log with a ClassifyHit's tier+reason.
    pub fn log_decision_for(
        &self,
        hit: &ClassifyHit,
        prompt: &str,
        model: &str,
        preflight: &str,
        fallbacks: &[String],
    ) {
        self.log_decision_with_reason(
            prompt,
            &hit.tier,
            model,
            preflight,
            fallbacks,
            Some(&hit.reason),
        )
    }

    pub async fn route(&self, prompt: &str) -> Value {
        let (tier, confidence) = self.classify(prompt).await;
        self.finish_route(tier, confidence, None, estimate_tokens(prompt))
            .await
    }

    pub async fn route_payload(&self, body: &Value, explicit_tier: Option<&str>) -> Value {
        if let Some(msgs) = body.get("messages").and_then(|v| v.as_array()) {
            if !msgs.is_empty() {
                let has_tools = body
                    .get("has_tools")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || body
                        .get("tools")
                        .and_then(|v| v.as_array())
                        .is_some_and(|t| !t.is_empty());
                let hit = self
                    .classify_for_request(msgs, has_tools, explicit_tier)
                    .await;
                return self
                    .finish_route(hit.tier, 1.0, Some(hit.reason), conversation_need_tokens(msgs))
                    .await;
            }
        }
        let prompt = body.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
        self.route(prompt).await
    }

    async fn finish_route(
        &self,
        tier: String,
        confidence: f64,
        reason: Option<String>,
        need_tokens: u64,
    ) -> Value {
        let cfg = self.config.read().await.clone();
        let (mut picked, tried_skips) = self
            .pick_model_fit_with_host_mode_and_skips(&tier, need_tokens, true)
            .await;
        if picked.is_none() {
            if let Some(last_tier) = cfg.tier_order.last() {
                if let Some(members) = cfg.tiers.get(last_tier) {
                    picked = members
                        .last()
                        .filter(|m| !self.scheduler.has_placements_for(m))
                        .cloned()
                        .map(|m| (m, None));
                }
            }
        }
        let model = picked.as_ref().map(|(m, _)| m.clone());
        let host = picked.as_ref().and_then(|(_, h)| h.clone());
        let wait_ms = model
            .as_deref()
            .map(|m| Self::wait_for_cfg(&cfg, m))
            .unwrap_or(0);
        let fallbacks: Vec<String> = cfg
            .tiers
            .get(&tier)
            .map(|ms| {
                ms.iter()
                    .filter(|m| model.as_deref() != Some(m.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        // Issue #23: name every fallback candidate the client did not get,
        // with the cause it was skipped for — the preflight reason when it
        // was tried and failed, `no_context` when its window cannot hold
        // `need_tokens`.
        let mut fallbacks_skipped: Vec<String> = Vec::new();
        for m in &fallbacks {
            let cause = tried_skips
                .iter()
                .find(|(tm, _)| tm == m)
                .map(|(_, r)| r.clone())
                .or_else(|| {
                    (!model_fits(&cfg.contexts, m, need_tokens)).then(|| "no_context".to_string())
                });
            if let Some(cause) = cause {
                fallbacks_skipped.push(format!("fallback: {m} skipped ({cause})"));
            }
        }
        let conf_rounded = (confidence * 1000.0).round() / 1000.0;
        json!({
            "tier": tier,
            "reason": reason.unwrap_or_else(|| "classified".to_string()),
            "confidence": conf_rounded,
            "model": model,
            "host": host,
            "preflight": if model.is_some() { "ensure" } else { "unavailable" },
            "wait_ms": wait_ms,
            "fallbacks": fallbacks,
            "fallbacks_skipped": fallbacks_skipped,
        })
    }

    pub async fn health(&self) -> Value {
        let cfg = self.config.read().await.clone();
        let mut latencies = self.preflight_latencies.lock().unwrap().clone();
        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p50 = if latencies.is_empty() {
            0.0
        } else {
            latencies[latencies.len() / 2]
        };
        let p95 = if latencies.is_empty() {
            0.0
        } else {
            let idx = ((latencies.len() as f64) * 0.95) as usize;
            latencies[idx.min(latencies.len() - 1)]
        };
        let dec = self.decisioning_status().await;
        let classifier = if !cfg.decisioning_url.is_empty() && !cfg.decisioning_model.is_empty() {
            "up"
        } else {
            "heuristic"
        };
        let (queued_requests, _queued_total, q_p50, q_p95) = self.scheduler.queue_stats();
        let c = self.counters.lock().unwrap();
        json!({
            "status": "ok",
            "requests_total": c.requests_total,
            "auto_routed": c.auto_routed,
            "passthrough": c.passthrough,
            "pool_routed": c.pool_routed,
            "direct_local": c.direct_local,
            "queued_requests": queued_requests,
            "queue_wait_p50_ms": (q_p50 * 10.0).round() / 10.0,
            "queue_wait_p95_ms": (q_p95 * 10.0).round() / 10.0,
            "preflight_ensure": c.preflight_ensure,
            "preflight_skip": c.preflight_skip,
            "fallbacks_used": c.fallbacks_used,
            "preflight_p50_ms": (p50 * 10.0).round() / 10.0,
            "preflight_p95_ms": (p95 * 10.0).round() / 10.0,
            "classifier": classifier,
            "decisioning": dec,
            "decisioning_state": dec,
            "decisioning_model": cfg.decisioning_model,
            "decisioning_method": cfg.decision_method,
            "decisioning_last": self.decisioning_health.lock().unwrap().last_engine,
            "tiers": cfg.tier_order,
        })
    }
}

#[cfg(test)]
mod busy_retry_tests {
    //! Issue #16: bounded wait-and-retry on busy 409s from the controller
    //! `/ensure` guard, instead of refusing the explicit request outright.
    use super::*;
    use axum::{routing::post, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn guard_cfg(controller_url: &str, busy_retry_ms: Option<u64>) -> Value {
        let mut v = json!({
            "controller_url": controller_url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"normal": 6000},
        });
        if let Some(b) = busy_retry_ms {
            v["busy_retry_ms"] = json!(b);
        }
        v
    }

    /// Mock `/ensure` whose responses are decided by the call count:
    /// the first `busy_until` calls answer with the oMLX solo-busy 409,
    /// anything else answers 200 loaded on host "studio".
    async fn mock_controller(busy_until: usize) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = {
            let calls = calls.clone();
            Router::new().route(
                "/ensure",
                post(move || {
                    let calls = calls.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if n < busy_until {
                            (
                                StatusCode::CONFLICT,
                                Json(json!({
                                    "model": "mid",
                                    "backend": "omlx",
                                    "error": "busy: solo model requires all memory; other models have active requests",
                                    "busy_models": ["glm-5.3"],
                                })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({"status": "loaded", "host": "studio"})),
                            )
                        }
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), calls)
    }

    async fn mock_controller_fixed(status: u16, payload: Value) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = {
            let calls = calls.clone();
            Router::new().route(
                "/ensure",
                post(move || {
                    let calls = calls.clone();
                    let payload = payload.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::from_u16(status).unwrap(),
                            Json(payload),
                        )
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), calls)
    }

    fn service(cfg: Value) -> RouterService {
        RouterService::with_options(cfg, "http://127.0.0.1:1", 0, Arc::new(TelemetryStore::new_default()), None)
    }

    fn busy_payload() -> Value {
        json!({
            "model": "mid",
            "backend": "omlx",
            "error": "busy: solo model requires all memory; other models have active requests",
            "busy_models": ["glm-5.3"],
        })
    }

    #[tokio::test]
    async fn busy_409_is_retried_and_eventually_succeeds() {
        let (url, calls) = mock_controller(2).await;
        let cfg_value = guard_cfg(&url, Some(1500));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let start = Instant::now();
        let result = router.guard_explicit(&cfg, "mid", None).await;
        let elapsed = start.elapsed();

        assert!(
            matches!(&result, Ok(out) if out.host.as_deref() == Some("studio")),
            "second explicit request must wait out the busy stream, got {result:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3, "ensure asked once, retried twice");
        assert!(
            elapsed < Duration::from_millis(1500),
            "retry must land inside the budget, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn zero_budget_refuses_immediately_without_retrying() {
        let (url, calls) = mock_controller(usize::MAX).await;
        let cfg_value = guard_cfg(&url, Some(0));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let start = Instant::now();
        let result = router.guard_explicit(&cfg, "mid", None).await;
        let elapsed = start.elapsed();

        assert!(result.is_err(), "budget 0 is the documented escape hatch: refuse now");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry when budget is 0");
        assert!(elapsed < Duration::from_millis(500), "refusal must be immediate, took {elapsed:?}");
    }

    #[tokio::test]
    async fn still_busy_after_budget_returns_the_409() {
        let (url, calls) = mock_controller(usize::MAX).await;
        let cfg_value = guard_cfg(&url, Some(450));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let start = Instant::now();
        let result = router.guard_explicit(&cfg, "mid", None).await;
        let elapsed = start.elapsed();

        let refusal = result.expect_err("a permanently busy slot must refuse");
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        assert!(calls.load(Ordering::SeqCst) > 1, "busy 409 must be retried");
        assert!(
            elapsed < Duration::from_millis(1200),
            "retry must stop at the budget, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn non_busy_4xx_is_never_retried() {
        let (url, calls) = mock_controller_fixed(
            400,
            json!({"error": {"message": "malformed ensure request"}}),
        )
        .await;
        let cfg_value = guard_cfg(&url, Some(1500));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let result = router.guard_explicit(&cfg, "mid", None).await;
        let refusal = result.expect_err("400 must surface unchanged");
        assert_eq!(refusal.status(), StatusCode::BAD_REQUEST);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "non-busy 4xx is never retried");
    }

    #[tokio::test]
    async fn permanent_409_is_never_retried() {
        // "insufficient memory" is a real refusal: waiting cannot free memory.
        let (url, calls) = mock_controller_fixed(
            409,
            json!({
                "model": "mid",
                "backend": "omlx",
                "error": "insufficient memory: mid needs 30 GB with headroom, 12 GB free on the engine's soft limit",
                "free_gb": 12.0,
                "needed_gb": 30.0,
            }),
        )
        .await;
        let cfg_value = guard_cfg(&url, Some(1500));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let refusal = router
            .guard_explicit(&cfg, "mid", None)
            .await
            .expect_err("memory refusals must surface");
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "permanent 409 is never retried");
    }

    #[test]
    fn busy_detection_separates_transient_from_permanent_409s() {
        assert!(ensure_refusal_is_busy(&json!({
            "model": "mid", "host": "studio", "status": "busy",
            "error": "busy: 2 in-flight router stream(s) on host 'studio'; refusing to swap",
        })));
        assert!(ensure_refusal_is_busy(&busy_payload()));
        assert!(!ensure_refusal_is_busy(&json!({
            "model": "mid", "status": "unavailable",
            "error": "omlx does not list model glm-5.3",
        })));
        assert!(!ensure_refusal_is_busy(&json!({
            "model": "mid", "status": "no_controllable_placement",
            "error": "no backend can load this model",
        })));
        assert!(!ensure_refusal_is_busy(&json!({
            "model": "mid", "status": "host_memory_cap", "errors": ["cap"],
        })));
        assert!(!ensure_refusal_is_busy(&json!({
            "model": "mid", "backend": "omlx",
            "error": "insufficient memory: mid needs 30 GB with headroom",
        })));
        assert!(!ensure_refusal_is_busy(&Value::Null));
    }

    #[test]
    fn backoff_doubles_per_attempt_and_stays_capped() {
        // jitter 0 pins the floor of each octave: 50, 100, 200, 400 — the
        // underlying delay doubles with every attempt (2^attempt).
        let d = |a: u32| busy_backoff_ms(a, 100, 1000, 0);
        assert_eq!((d(0), d(1), d(2), d(3)), (50, 100, 200, 400));
        // No jitter value can push a sleep past the cap, however long the
        // busy streak runs.
        for jitter in [0u64, 7, 999, u64::MAX] {
            assert!(busy_backoff_ms(20, 100, 800, jitter) <= 800);
        }
        // Jitter spreads the sleep within [delay/2, delay] (attempt 1 has
        // delay 200, so the window is [100, 200]).
        let lo = busy_backoff_ms(1, 100, 1000, 0);
        let hi = busy_backoff_ms(1, 100, 1000, u64::MAX);
        assert_eq!(lo, 100);
        assert!(hi >= lo && hi <= 200);
    }

    #[test]
    fn retry_after_is_honored_but_capped() {
        assert_eq!(parse_retry_after_ms("2", 5_000), Some(2_000));
        assert_eq!(parse_retry_after_ms(" 3 ", 5_000), Some(3_000));
        assert_eq!(parse_retry_after_ms("30", 5_000), Some(5_000), "cap the hint");
        assert_eq!(
            parse_retry_after_ms("Wed, 21 Oct 2026 07:28:00 GMT", 5_000),
            None,
            "HTTP-date falls back to backoff"
        );
        assert_eq!(parse_retry_after_ms("soon", 5_000), None);
    }

    #[test]
    fn cluster_retry_budget_shares_one_window_across_callers() {
        let budget = BusyRetryBudget::default();
        assert_eq!(budget.try_reserve(100, 60), Some(60));
        assert_eq!(budget.try_reserve(100, 60), Some(40), "partial grant, no overrun");
        assert_eq!(budget.try_reserve(100, 10), None, "window exhausted");
    }

    #[tokio::test]
    async fn busy_retry_honors_upstream_retry_after_header() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = {
            let calls = calls.clone();
            Router::new().route(
                "/ensure",
                post(move || {
                    let calls = calls.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        let resp: axum::response::Response = if n == 0 {
                            (
                                StatusCode::CONFLICT,
                                [(reqwest::header::RETRY_AFTER, "1")],
                                Json(busy_payload()),
                            )
                                .into_response()
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({"status": "loaded", "host": "studio"})),
                            )
                                .into_response()
                        };
                        resp
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg_value = guard_cfg(&format!("http://127.0.0.1:{port}"), Some(2500));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let start = Instant::now();
        let result = router.guard_explicit(&cfg, "mid", None).await;
        let elapsed = start.elapsed();

        assert!(
            matches!(&result, Ok(out) if out.host.as_deref() == Some("studio")),
            "Retry-After wait must land inside the budget, got {result:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            elapsed >= Duration::from_millis(1000),
            "the 1 s Retry-After must be honored, slept only {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn cluster_retry_budget_throttles_parallel_guards() {
        let (url, _calls) = mock_controller(usize::MAX).await;
        let mut cfg_value = guard_cfg(&url, Some(1500));
        cfg_value["busy_retry_budget_ms"] = json!(100);
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let start = Instant::now();
        let (first, second) = tokio::join!(
            router.guard_explicit(&cfg, "mid", None),
            router.guard_explicit(&cfg, "mid", None),
        );
        assert!(
            first.is_err() && second.is_err(),
            "a busy host with an exhausted cluster budget must refuse"
        );
        assert!(
            start.elapsed() < Duration::from_millis(1000),
            "parallel guards must not each burn the full 1500 ms budget together"
        );
    }
}

#[cfg(test)]
mod issue137_tests {
    //! Issue #137: the preflight/memory guard runs BEFORE the slot lease is
    //! acquired — a guard-refused request must cause zero lease
    //! acquire/release churn, never momentarily pinning capacity a
    //! concurrent request could use.
    use super::*;
    use axum::{routing::post, Router};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Config with a scheduled placement for "mid" and no backend state, so
    /// the scheduler sees the placement as eligible but cold (guard needed).
    fn placement_cfg(controller_url: &str) -> Value {
        json!({
            "controller_url": controller_url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"normal": 6000},
            "busy_retry_ms": 0,
            "placements": [{
                "model": "mid",
                "host": "studio",
                "backend": "omlx",
                "model_id": "mid",
                "max_parallel": 2,
                "context": 32768,
                "memory_gb": 12.0,
                "family": "mid"
            }]
        })
    }

    async fn ensure_mock(status: u16, payload: Value) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = {
            let calls = calls.clone();
            Router::new().route(
                "/ensure",
                post(move || {
                    let calls = calls.clone();
                    let payload = payload.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::from_u16(status).unwrap(),
                            Json(payload),
                        )
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), calls)
    }

    fn lease_totals(router: &RouterService) -> (u64, u64) {
        let snap = router
            .scheduler
            .debug_snapshot(&HashMap::new(), &HashSet::new());
        (
            snap["leases_acquired_total"].as_u64().unwrap(),
            snap["leases_released_total"].as_u64().unwrap(),
        )
    }

    #[tokio::test]
    async fn guard_refusal_records_zero_lease_churn() {
        // A permanent (non-busy) 409 is refused on the first /ensure call.
        let (url, calls) = ensure_mock(
            409,
            json!({
                "model": "mid",
                "backend": "omlx",
                "error": "insufficient memory: mid needs 30 GB with headroom, 12 GB free",
            }),
        )
        .await;
        let router = Arc::new(RouterService::with_options(
            placement_cfg(&url),
            "http://127.0.0.1:1",
            0,
            Arc::new(TelemetryStore::new_default()),
            None,
        ));
        assert!(router.scheduler.has_placements_for("mid"));
        let st = AppState {
            router: Arc::clone(&router),
            site_path: None,
        };
        let body = json!({"model": "mid", "messages": [{"role": "user", "content": "hi"}]});
        let resp = handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "hi".to_string(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT, "guard 409 must surface");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the guard ran exactly once");
        let (acquired, released) = lease_totals(&router);
        assert_eq!(acquired, 0, "a guard-refused request must not acquire a lease");
        assert_eq!(released, 0, "a guard-refused request must not release a lease");
    }

    #[tokio::test]
    async fn guard_approval_admits_exactly_one_lease() {
        let (url, calls) =
            ensure_mock(200, json!({"status": "loaded", "host": "studio"})).await;
        let router = Arc::new(RouterService::with_options(
            placement_cfg(&url),
            "http://127.0.0.1:1",
            0,
            Arc::new(TelemetryStore::new_default()),
            None,
        ));
        let st = AppState {
            router: Arc::clone(&router),
            site_path: None,
        };
        let body = json!({"model": "mid", "messages": [{"role": "user", "content": "hi"}]});
        // The forward to the unreachable litellm URL fails fast; admission
        // (guard first, then exactly one lease) is what this test proves.
        let _resp = handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "hi".to_string(),
        )
        .await;
        assert!(calls.load(Ordering::SeqCst) >= 1, "the guard ran before admission");
        let (acquired, _released) = lease_totals(&router);
        assert_eq!(acquired, 1, "an approved request admits exactly one lease");
    }
}

#[cfg(test)]
mod issue82_tests {
    //! Issue #82: the request path must not hold the config read guard
    //! across the controller guard await. A config reload (write lock,
    //! e.g. TUI/dashboard/CLI `/reload`) has to acquire while a slow
    //! `/ensure` is in flight, or unrelated requests stall behind it.
    use super::*;
    use axum::Router;
    use tokio::sync::Notify;

    /// Mock controller whose `/ensure` signals arrival, then delays the
    /// response by `delay` — the window in which a held read guard would
    /// block a config writer.
    async fn slow_ensure_controller(delay: Duration) -> (String, Arc<Notify>) {
        let notify = Arc::new(Notify::new());
        let app = {
            let notify = notify.clone();
            Router::new().route(
                "/ensure",
                post(move || {
                    let notify = notify.clone();
                    async move {
                        notify.notify_one();
                        tokio::time::sleep(delay).await;
                        (
                            StatusCode::OK,
                            Json(json!({"status": "loaded", "host": "studio"})),
                        )
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), notify)
    }

    #[tokio::test]
    async fn config_write_acquires_while_slow_ensure_is_in_flight() {
        let (url, ensure_started) = slow_ensure_controller(Duration::from_millis(800)).await;
        let cfg_value = json!({
            "controller_url": url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"normal": 6000},
            "busy_retry_ms": 0,
        });
        let router = Arc::new(RouterService::with_options(
            cfg_value,
            "http://127.0.0.1:1",
            0,
            Arc::new(TelemetryStore::new_default()),
            None,
        ));
        let st = AppState {
            router: router.clone(),
            site_path: None,
        };
        let body = json!({
            "model": "mid",
            "messages": [{"role": "user", "content": "hi"}],
        });
        let request = tokio::spawn(handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "hi".to_string(),
        ));

        // The slow /ensure is now in flight inside the request handler.
        ensure_started.notified().await;

        // A held read guard across the guard_explicit await would keep this
        // write lock waiting for the full controller delay (~800ms).
        let acquired =
            tokio::time::timeout(Duration::from_millis(300), router.config.write()).await;
        assert!(
            acquired.is_ok(),
            "config write lock blocked behind a request-path read guard (issue #82)"
        );
        drop(acquired.unwrap());

        // Upstream (port 1) is unreachable by design; we only care that the
        // spawned request completed rather than deadlocked.
        let _ = request.await;
    }
}

#[cfg(test)]
mod sticky_atomic_tests {
    #![allow(unused_imports)]
    //! Issue #81: sticky-tier persistence must not share one tmp filename
    //! between concurrent flushes (a fixed "json.tmp" lets two writers
    //! interleave and one rename clobber the other mid-write).

    #[test]
    fn concurrent_sticky_writes_never_interleave() {
        use std::path::PathBuf;
        let dir = std::env::temp_dir().join(format!(
            "cuttle-sticky-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sticky.json");

        // Two distinct payloads, written concurrently many times. Whatever
        // wins each rename, the surviving file must be exactly one payload —
        // never a mix of both.
        let a = vec![b'a'; 200_000];
        let b = vec![b'b'; 200_000];
        let pa: PathBuf = path.clone();
        let pb: PathBuf = path.clone();
        let (ca, cb) = (a.clone(), b.clone());
        let ta = std::thread::spawn(move || {
            for _ in 0..20 {
                let _ = crate::router::telemetry::write_atomic(&pa, &ca);
            }
        });
        let tb = std::thread::spawn(move || {
            for _ in 0..20 {
                let _ = crate::router::telemetry::write_atomic(&pb, &cb);
            }
        });
        ta.join().unwrap();
        tb.join().unwrap();

        let got = std::fs::read(&path).unwrap();
        assert!(
            got == a || got == b,
            "torn write: file is {} bytes with mixed content",
            got.len()
        );

        // No tmp leftovers either.
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "tmp leftovers: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod issue81_tests {
    //! Issue #81: the append-only decision log must stay size-bounded. Once
    //! the live file exceeds `log_cap_bytes()`, `log_decision_with_reason`
    //! rotates it to a single `.1` generation and keeps logging into a fresh
    //! live file with the same JSON-lines format.
    use super::*;

    #[test]
    fn decision_log_rotates_once_over_cap_and_keeps_logging() {
        let dir = tempfile::TempDir::new().unwrap();
        let log_path = dir.path().join("decisions.jsonl");

        // Exceed any cap this test binary can resolve (default 50 MB; the
        // telemetry tests only ever set 2 MB) without touching
        // CUTTLE_LOG_CAP_MB, so cap-resolution races cannot affect the test.
        let filler_len = 51 * 1024 * 1024;
        std::fs::write(&log_path, vec![b'x'; filler_len]).unwrap();

        let config = json!({
            "controller_url": "http://127.0.0.1:1",
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
        });
        let mut service = RouterService::new(config, "http://127.0.0.1:1/v1", 4000);
        // Override the env-derived path so the test does not depend on or
        // mutate CUTTLE_DECISION_LOG.
        service.decision_log_path = log_path.clone();

        service.log_decision_with_reason("prompt", "small", "m", "p", &[], None);

        let rotated = dir.path().join("decisions.jsonl.1");
        assert!(rotated.exists(), "over-cap decision log must rotate to .1");
        assert_eq!(
            std::fs::metadata(&rotated).unwrap().len() as usize,
            filler_len,
            "rotation must keep the whole over-cap generation"
        );

        // Logging continues on a fresh live file, same line format.
        let live = std::fs::read_to_string(&log_path).unwrap();
        let entry: Value = live.lines().last().unwrap().parse().unwrap();
        assert_eq!(entry["tier"], "small");
        assert_eq!(entry["prompt_hash"].as_str().unwrap().len(), 16);
    }
}

#[cfg(test)]
mod issue33_tests {
    //! Issue #33: litellm echoes the deployment alias (`model@host`) in
    //! response `model` fields; every client-facing response must carry the
    //! canonical requested name instead.
    use super::*;
    use axum::{routing::post, Json, Router};

    /// Mock litellm that always echoes `model@host` in the response body.
    async fn mock_alias_upstream() -> String {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "id": "cmpl-1",
                    "model": "m@h",
                    "choices": [{"message": {"role": "assistant", "content": "hi"}}],
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn canonical_name_strips_alias_only_when_echoed_carries_one() {
        assert_eq!(canonical_model_name("m", "m@h"), "m");
        assert_eq!(canonical_model_name("m@h", "m@h"), "m");
        assert_eq!(canonical_model_name("m", "m"), "m");
        // Degenerate empty requested name falls back to the echoed base.
        assert_eq!(canonical_model_name("", "m@h"), "m");
    }

    #[tokio::test]
    async fn blocking_response_model_alias_is_rewritten() {
        let url = mock_alias_upstream().await;
        let router = RouterService::new(json!({}), &url, 0);
        let body = json!({"model": "m", "messages": []});
        let resp =
            forward_upstream("/v1/chat/completions", &HeaderMap::new(), &body, &router, None, None, None, None)
                .await;
        let status = resp.status();
        let declared: usize = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .parse()
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["model"], "m");
        assert_eq!(declared, bytes.len(), "Content-Length must match the rewritten bytes");
    }

    #[tokio::test]
    async fn sse_chunks_with_alias_are_rewritten_and_others_pass_through() {
        // Frame 1 and 2 arrive in separate network chunks; frame 2's `model`
        // alias is split across the chunk boundary to prove the carry buffer
        // re-frames correctly. Frame 3 has no '@' and must stay byte-identical.
        let app = {
            let chunks: Vec<Bytes> = vec![
                Bytes::from("data: {\"model\":\"m@h\"}\n\n"),
                Bytes::from("data: {\"mod"),
                Bytes::from("el\":\"m@h\"}\n\n"),
                Bytes::from("data: {\"model\":\"m\"}\n\n"),
                Bytes::from("data: [DONE]\n\n"),
            ];
            Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    let chunks = chunks.clone();
                    async move {
                        let stream = futures_util::stream::iter(
                            chunks.into_iter().map(Ok::<_, std::io::Error>),
                        );
                        let mut resp = Response::new(Body::from_stream(stream));
                        *resp.status_mut() = StatusCode::OK;
                        resp.headers_mut().insert(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/event-stream"),
                        );
                        resp
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let router = RouterService::new(json!({}), &url, 0);
        let body = json!({"model": "m", "stream": true});
        let resp =
            forward_upstream("/v1/chat/completions", &HeaderMap::new(), &body, &router, None, None, None, None)
                .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(
            text,
            "data: {\"model\":\"m\"}\n\ndata: {\"model\":\"m\"}\n\ndata: {\"model\":\"m\"}\n\ndata: [DONE]\n\n"
        );
    }
}

#[cfg(test)]
mod issue39_tests {
    //! Issue #39: a forward that fails before litellm answers (connect
    //! refused, guard refusal) must leave one `forward_failed` JSON line in
    //! the decision log — same file, same rotation guard, best-effort.
    use super::*;

    fn test_service(log_path: PathBuf) -> RouterService {
        let mut service = RouterService::new(
            json!({
                "controller_url": "http://127.0.0.1:1",
                "tier_order": ["normal"],
                "tiers": {"normal": ["mid"]},
                "criteria": {"normal": "routine coding"},
                "default_tier": "normal",
            }),
            "http://127.0.0.1:1/v1",
            0,
        );
        // Point the decision log at the test's temp file (same override the
        // issue81 tests use) so the test never depends on env globals.
        service.decision_log_path = log_path;
        service
    }

    #[tokio::test]
    async fn refused_upstream_records_one_forward_failed_line() {
        let dir = tempfile::TempDir::new().unwrap();
        let log_path = dir.path().join("decisions.jsonl");
        let service = test_service(log_path.clone());
        // Port 1 on loopback: nothing listens, so the connect is refused
        // before litellm can answer.
        let body = json!({"model": "m", "messages": []});
        let resp = forward_upstream(
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            &service,
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);

        let log = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 1, "exactly one failure record expected: {log}");
        let entry: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(entry["event"], "forward_failed");
        assert_eq!(entry["model"], "m");
        assert_eq!(entry["phase"], "upstream_connect");
        assert!(entry["error"].as_str().is_some_and(|e| !e.is_empty()));
        assert!(entry["ts"].as_f64().is_some());
    }
}


#[cfg(test)]
mod issue75_tests {
    //! Issue #75: `POST /v1/messages/count_tokens` answers with a local
    //! estimate and never touches the controller, the engine, or the cloud.
    //! Every test below points both the controller and the litellm upstream
    //! at a mock that PANICS on any request, so a successful 200 proves the
    //! endpoint did pure local arithmetic.
    use super::*;

    /// Mock controller/upstream that panics if it is ever hit. A panic in an
    /// axum handler kills the connection task, so the client sees a transport
    /// error instead of a response — the 200 assertions below are the proof.
    fn panic_handler() -> Response {
        panic!("issue75: count_tokens must never contact controller or upstream")
    }

    async fn panic_on_any_request() -> String {
        let app = AxumRouter::new().fallback(|| async move { panic_handler() });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    /// Full router app whose controller_url and litellm_url both point at the
    /// panic mock; the app is served on an ephemeral port.
    async fn served_count_tokens_app() -> String {
        let mock = panic_on_any_request().await;
        let cfg = json!({
            "controller_url": mock,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
        });
        let (app, _) = create_app(cfg, mock, 0, None);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            // Serve with ConnectInfo like `run_router` does, so the issue #127
            // API-key gate sees a loopback peer.
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });
        format!("http://127.0.0.1:{port}")
    }

    fn sample_body(model: &str) -> Value {
        json!({
            "model": model,
            "system": "You are a concise assistant.",
            "messages": [
                {"role": "user", "content": "Summarize the tradeoffs of SQLite vs Postgres."},
                {"role": "assistant", "content": [{"type": "text", "text": "SQLite embeds; Postgres serves."}]},
            ],
            "tools": [{
                "name": "get_weather",
                "description": "Fetch current weather for a city.",
                "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}},
            }],
        })
    }

    #[tokio::test]
    async fn counts_system_messages_and_tools_with_estimate_header() {
        let base = served_count_tokens_app().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!("{base}/v1/messages/count_tokens"))
            .json(&sample_body("claude-sonnet-4-5"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("x-cuttle-estimate")
                .and_then(|v| v.to_str().ok()),
            Some("true"),
            "estimate responses must be flagged so consumers can tell them from an engine tokenizer"
        );
        let body: Value = resp.json().await.unwrap();
        let tokens = body["input_tokens"].as_u64().expect("input_tokens field");
        assert!(tokens > 0, "system + messages + tools must count: {body}");
    }

    #[tokio::test]
    async fn invalid_body_is_400() {
        let base = served_count_tokens_app().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for bad in [
            json!({"model": "auto"}),
            json!({"model": "auto", "messages": "nope"}),
        ] {
            let resp = client
                .post(format!("{base}/v1/messages/count_tokens"))
                .json(&bad)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "body {bad}");
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["error"]["type"], "invalid_request_error");
        }
    }

    #[tokio::test]
    async fn model_auto_counts_identically_to_a_named_model() {
        let base = served_count_tokens_app().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let extra = json!({
            "role": "user",
            "content": "And which should I pick for a local-first app?",
        });
        let mut auto = sample_body("auto");
        auto["messages"].as_array_mut().unwrap().push(extra.clone());
        let mut named = sample_body("claude-sonnet-4-5");
        named["messages"].as_array_mut().unwrap().push(extra);
        let a: Value = client
            .post(format!("{base}/v1/messages/count_tokens"))
            .json(&auto)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let n: Value = client
            .post(format!("{base}/v1/messages/count_tokens"))
            .json(&named)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(a["input_tokens"], n["input_tokens"], "`model` must not affect the count");
    }
}

#[cfg(test)]
mod issue88_tests {
    //! Issue #88: `model: auto` must not pay a decisioning-model round-trip on
    //! every turn of a conversation. The first successful classification is
    //! sticky for the whole conversation and continuations ride it at zero
    //! round-trips. A failed classification (decisioning down or unparseable)
    //! falls back to the heuristic but must never be cached as if the
    //! classifier had agreed — that would poison the session.
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn config_fixture(dec_url: &str) -> Value {
        json!({
            "controller_url":dec_url.trim_end_matches("/v1"),
            "placements":[{"host":"local","backend":"test","model":"decider","model_id":"decider","gateway_url":dec_url}],
            "decisioning_url": dec_url,
            "decisioning_model": "decider",
            "tier_order": ["trivial", "normal", "heavy"],
            "tiers": {
                "trivial": ["small"],
                "normal": ["mid"],
                "heavy": ["big"],
            },
            "criteria": {
                "trivial": "small fast answers",
                "normal": "routine coding",
                "heavy": "frontier judgment",
            },
            "default_tier": "normal",
        })
    }

    /// Counting mock decisioning endpoint: counts every POST and answers the
    /// given tier while `healthy`, otherwise unparseable garbage that forces
    /// the heuristic fallback.
    async fn counting_decider(
        healthy_tier: &'static str,
    ) -> (String, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicBool::new(true));
        let c = Arc::clone(&calls);
        let h = Arc::clone(&healthy);
        let app = AxumRouter::new().route(
            "/v1/chat/completions",
            post(move || {
                let c = Arc::clone(&c);
                let h = Arc::clone(&h);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    let content = if h.load(Ordering::SeqCst) {
                        format!(r#"{{"tier": "{healthy_tier}", "confidence": 0.9}}"#)
                    } else {
                        "sorry, I cannot answer that".to_string()
                    };
                    Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": content}}]
                    }))
                }
            }),
        ).route("/state", axum::routing::get(|| async {
            Json(json!({"backends":{"local/test":{
                "probed_at":SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
                "models":[{"id":"decider"}]
            }}}))
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}/v1"), calls, healthy)
    }

    fn router_for(dec_url: String) -> RouterService {
        RouterService::with_sticky_path(
            config_fixture(&dec_url),
            "http://127.0.0.1:1/v1",
            4000,
            None,
        )
    }

    fn msg(role: &str, content: &str) -> Value {
        json!({"role": role, "content": content})
    }

    #[tokio::test]
    async fn two_turns_of_one_conversation_call_decisioning_exactly_once() {
        let (url, calls, _healthy) = counting_decider("heavy").await;
        let service = router_for(url);
        let turn1 = vec![msg(
            "user",
            "Design and architect a cross-repo migration strategy for the cluster controller.",
        )];
        let hit1 = service.classify_for_request(&turn1, false, None).await;
        assert_eq!(hit1.tier, "heavy");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "conversation start classifies once"
        );

        // A substantive (non-stub) continuation of the SAME conversation.
        let turn2 = vec![
            msg(
                "user",
                "Design and architect a cross-repo migration strategy for the cluster controller.",
            ),
            msg("assistant", "Here is the migration plan..."),
            msg(
                "user",
                "Now add rollout tests for each phase of that plan.",
            ),
        ];
        let hit2 = service.classify_for_request(&turn2, false, None).await;
        assert_eq!(hit2.tier, "heavy", "continuation rides the conversation tier");
        assert!(
            hit2.reason.starts_with("sticky"),
            "reason must name sticky reuse: {}",
            hit2.reason
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "continuation must not pay a classifier round-trip"
        );
    }

    #[tokio::test]
    async fn a_new_conversation_classifies_again() {
        let (url, calls, _healthy) = counting_decider("heavy").await;
        let service = router_for(url);
        let conv_a = vec![msg(
            "user",
            "Design and architect a cross-repo migration strategy for the cluster controller.",
        )];
        service.classify_for_request(&conv_a, false, None).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let conv_b = vec![msg(
            "user",
            "Summarise yesterday's standup notes into three bullet points.",
        )];
        let hit_b = service.classify_for_request(&conv_b, false, None).await;
        assert_eq!(hit_b.tier, "heavy");
        assert!(
            !hit_b.reason.starts_with("sticky"),
            "new conversation must not ride a stale tier: {}",
            hit_b.reason
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a new conversation must classify"
        );
    }

    #[tokio::test]
    async fn failed_classification_falls_back_without_poisoning_the_next_turn() {
        let (url, calls, healthy) = counting_decider("heavy").await;
        healthy.store(false, Ordering::SeqCst);
        let service = router_for(url);
        let turn1 = vec![msg("user", "fix the typo in readme")];
        let hit1 = service.classify_for_request(&turn1, false, None).await;
        assert_eq!(
            hit1.tier, "normal",
            "failed classification falls back to the heuristic (default tier), \n             not the classifier's answer"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Decisioning recovers. The failed turn must NOT have cached its
        // heuristic tier, so the next turn reclassifies for real.
        healthy.store(true, Ordering::SeqCst);
        let turn2 = vec![
            msg("user", "fix the typo in readme"),
            msg("assistant", "fixed"),
            msg(
                "user",
                "also update the changelog entry for today's release",
            ),
        ];
        let hit2 = service.classify_for_request(&turn2, false, None).await;
        assert_eq!(
            hit2.tier, "heavy",
            "recovered classifier must win on the next turn"
        );
        assert!(
            !hit2.reason.starts_with("sticky"),
            "a poisoned cache would ride a stale tier: {}",
            hit2.reason
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod issue79_guard_tests {
    //! Issue #79: the context guard must measure the whole conversation
    //! payload — the same sum `/route` reports — not just the last user
    //! turn. A 200k-token transcript ending in "ok" must not slip past a
    //! small context model.
    use super::*;

    fn guard_state(context_limit: u64) -> AppState {
        let cfg_value = json!({
            "controller_url": "http://127.0.0.1:1",
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "contexts": {"mid": context_limit},
            "wait_ms": {"mid": 0},
        });
        let router = RouterService::new(cfg_value, "http://127.0.0.1:1/v1", 0);
        AppState {
            router: Arc::new(router),
            site_path: None,
        }
    }

    async fn body_of(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn long_conversation_with_short_last_turn_is_refused() {
        // 2000 chars ≈ 516 tokens against a 200-token window; the last turn
        // is "ok", which the old last-user-turn-only guard measured.
        let st = guard_state(200);
        let body = json!({
            "model": "mid",
            "messages": [
                {"role": "user", "content": "x".repeat(2_000)},
                {"role": "assistant", "content": "sure"},
                {"role": "user", "content": "ok"},
            ],
        });
        let resp = handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "ok".to_string(),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "the full transcript overflows the 200-token window; the guard must refuse before forwarding"
        );
        let parsed = body_of(resp).await;
        assert_eq!(parsed["error"]["type"], "context_length_error");
        assert!(
            parsed["error"]["needed_tokens"].as_u64().unwrap() > 200,
            "needed_tokens must reflect the whole conversation: {parsed}"
        );
    }

    #[tokio::test]
    async fn short_conversation_still_passes_the_guard() {
        let st = guard_state(200);
        let body = json!({
            "model": "mid",
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
                {"role": "user", "content": "ok"},
            ],
        });
        let resp = handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "ok".to_string(),
        )
        .await;
        // The guard passes; the forward to the unreachable litellm (port 1)
        // proves the request left the guard intact.
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn prompt_only_path_is_unchanged() {
        // No messages: the guard still measures the prompt string alone.
        let st = guard_state(200);
        let body = json!({"model": "mid", "messages": []});
        let resp = handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "x".repeat(2_000),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

#[cfg(test)]
mod issue23_reason_tests {
    //! Issue #23: the router says why. `/route` names the cause of every
    //! skipped fallback candidate, and guard 409s carry a `reason`
    //! alongside the controller's error string.
    use super::*;
    use axum::{routing::post, Json, Router};

    /// Mock controller whose `/ensure` always answers the oMLX busy 409.
    async fn busy_ensure_controller() -> String {
        let app = Router::new().route(
            "/ensure",
            post(|| async {
                (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "model": "mid",
                        "status": "busy",
                        "error": "busy: solo model requires all memory; other models have active requests",
                        "busy_models": ["glm-5.3"],
                    })),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn route_names_the_cause_of_skipped_fallback_candidates() {
        let url = busy_ensure_controller().await;
        let cfg_value = json!({
            "controller_url": url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["small", "mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"default": 0},
            "busy_retry_ms": 0,
        });
        let router = RouterService::new(cfg_value, "http://127.0.0.1:1/v1", 0);
        let res = router
            .route_payload(
                &json!({"messages": [{"role": "user", "content": "fix the typo in readme"}]}),
                None,
            )
            .await;
        // Both candidates dry-run to the busy 409; the last tier member is
        // picked, and the skipped candidate must be named with its cause.
        assert_eq!(res["model"], "mid");
        let skips = res["fallbacks_skipped"]
            .as_array()
            .unwrap_or_else(|| panic!("route must report skipped candidates: {res}"));
        assert!(
            skips
                .iter()
                .any(|s| s.as_str() == Some("fallback: small skipped (busy)")),
            "skipped candidates must be named with their cause: {skips:?}"
        );
    }

    #[tokio::test]
    async fn guard_409_carries_a_reason_beside_the_error_string() {
        let url = busy_ensure_controller().await;
        let cfg_value = json!({
            "controller_url": url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"mid": 6000},
            "busy_retry_ms": 0,
        });
        let router = RouterService::new(cfg_value.clone(), "http://127.0.0.1:1/v1", 0);
        let cfg = RouterConfig::from_value(&cfg_value);
        let refusal = router
            .guard_explicit(&cfg, "mid", None)
            .await
            .expect_err("a busy slot with zero budget must refuse");
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(refusal.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            parsed["reason"].as_str(),
            Some("busy: solo model requires all memory; other models have active requests"),
            "the refusal must carry a reason beside the controller error: {parsed}"
        );
    }

    #[tokio::test]
    async fn host_affinity_remembers_and_forwards_preferred_host_to_ensure() {
        let seen_pref = Arc::new(Mutex::new(None::<String>));
        let seen_pref_srv = Arc::clone(&seen_pref);
        let app = AxumRouter::new().route(
            "/ensure",
            post(move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                let seen = Arc::clone(&seen_pref_srv);
                async move {
                    *seen.lock().unwrap() = q.get("preferred_host").cloned();
                    Json(json!({"host": "studio", "backend": "omlx", "status": "loaded"}))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg_value = json!({
            "controller_url": format!("http://{addr}"),
            "busy_retry_ms": 1500,
            "tiers": {"normal": ["mid"]},
            "wait_ms": {"default": 1500}
        });
        let router = RouterService::new(cfg_value.clone(), "http://127.0.0.1:4001", 4000);
        let cfg = RouterConfig::from_value(&cfg_value);

        router.remember_host("sess-1", "mid", "studio");
        let pref = router.preferred_host("sess-1", "mid");
        assert_eq!(pref.as_deref(), Some("studio"));

        let outcome = router
            .guard_explicit(&cfg, "mid", pref.as_deref())
            .await
            .unwrap();
        assert_eq!(outcome.host.as_deref(), Some("studio"));
        assert_eq!(outcome.backend.as_deref(), Some("omlx"));
        assert_eq!(seen_pref.lock().unwrap().as_deref(), Some("studio"));
    }

    #[test]
    fn inject_cuttle_metadata_merges_on_openai_and_skips_anthropic_messages() {
        let mut openai = json!({
            "model": "qwen4-35b",
            "metadata": {"trace_id": "abc"}
        });
        inject_cuttle_metadata(&mut openai, "/v1/chat/completions", "studio", Some("omlx"));
        assert_eq!(openai["metadata"]["trace_id"], "abc");
        assert_eq!(openai["metadata"]["cuttle_host"], "studio");
        assert_eq!(openai["metadata"]["cuttle_backend"], "omlx");

        let mut anthropic = json!({
            "model": "qwen4-35b",
            "metadata": {"user_id": "u1"}
        });
        inject_cuttle_metadata(&mut anthropic, "/v1/messages", "studio", Some("omlx"));
        assert!(anthropic["metadata"].get("cuttle_host").is_none());
    }

    #[tokio::test]
    async fn concurrent_explicit_ensures_serialize_slot_reservation() {
        let app = AxumRouter::new().route(
            "/ensure",
            post(move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                let inflight = q.get("inflight").cloned().unwrap_or_default();
                if inflight.contains("framework=1") {
                    Json(json!({"host": "studio", "backend": "omlx", "status": "loaded"}))
                } else {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Json(json!({"host": "framework", "backend": "llama_swap", "status": "loaded"}))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg_value = json!({
            "controller_url": format!("http://{addr}"),
            "busy_retry_ms": 1500,
            "tiers": {"normal": ["mid"]},
            "wait_ms": {"default": 1500}
        });
        let router = Arc::new(RouterService::new(cfg_value.clone(), "http://127.0.0.1:4001", 4000));
        let cfg = RouterConfig::from_value(&cfg_value);

        let r1 = Arc::clone(&router);
        let c1 = cfg.clone();
        let r2 = Arc::clone(&router);
        let c2 = cfg.clone();

        let reserve = |r: Arc<RouterService>, c: RouterConfig| async move {
            let lock = r.ensure_lock("mid");
            let guard = lock.lock().await;
            let outcome = r.guard_explicit(&c, "mid", None).await.unwrap();
            let host = outcome.host.unwrap();
            let tracker = r.telemetry.begin_stream("mid", host.clone(), None);
            drop(guard);
            (host, tracker)
        };

        let ((h1, _t1), (h2, _t2)) = tokio::join!(reserve(r1, c1), reserve(r2, c2));
        let mut hosts = vec![h1, h2];
        hosts.sort();
        assert_eq!(hosts, vec!["framework".to_string(), "studio".to_string()]);
    }
}

#[cfg(test)]
mod issue127_tests {
    //! Issue #127: API-key authentication on every router endpoint. The gate
    //! reads `router_api_key` from the router config and compares the
    //! `x-api-key` header in constant time. `/healthz` stays open; with no
    //! key configured only loopback peers are served (remote clients fail
    //! closed with 401).
    use super::*;

    fn cfg_with_key(key: &str) -> Value {
        json!({
            "controller_url": "http://127.0.0.1:1",
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "router_api_key": key,
        })
    }

    /// Serve the real `create_app` on loopback with `ConnectInfo`, exactly
    /// the way `run_router` does, so the gate sees a real peer address.
    async fn served(key: &str) -> String {
        let (app, _) = create_app(cfg_with_key(key), "http://127.0.0.1:1", 0, None);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });
        format!("http://127.0.0.1:{port}")
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn configured_key_missing_header_is_401_with_json_error() {
        let base = served("sk-test-127").await;
        let resp = client().get(format!("{base}/telemetry")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body: Value = resp.json().await.unwrap();
        assert!(
            body.get("error").is_some(),
            "401 must carry a JSON error body: {body}"
        );
    }

    #[tokio::test]
    async fn configured_key_wrong_header_is_401() {
        let base = served("sk-test-127").await;
        let resp = client()
            .get(format!("{base}/telemetry"))
            .header("x-api-key", "sk-wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn configured_key_right_header_passes() {
        let base = served("sk-test-127").await;
        let resp = client()
            .get(format!("{base}/telemetry"))
            .header("x-api-key", "sk-test-127")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn healthz_stays_open_with_key_configured() {
        let base = served("sk-test-127").await;
        let resp = client().get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn no_key_loopback_behavior_unchanged() {
        let base = served("").await;
        let resp = client().get(format!("{base}/telemetry")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let resp = client().get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn protected_endpoints_all_gated_when_key_configured() {
        // Spot-check a spread of endpoints: every non-/healthz route answers
        // 401 without the key, including the catch-all passthrough prefix.
        let base = served("sk-test-127").await;
        for path in [
            "/route",
            "/telemetry",
            "/schedule",
            "/capacity",
            "/reload",
            "/v1/chat/completions",
            "/v1/messages",
            "/v1/messages/count_tokens",
            "/v1/responses",
            "/proxy/litellm/v1/models",
            "/anything/else",
        ] {
            let resp = client()
                .get(format!("{base}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::UNAUTHORIZED,
                "GET {path} must be gated by the API key"
            );
        }
    }

    #[test]
    fn auth_decision_matrix() {
        // Configured key: exact header required, loopback included.
        assert!(!auth_decision("sk-real", None, true));
        assert!(!auth_decision("sk-real", None, false));
        assert!(!auth_decision("sk-real", Some("sk-wrong"), true));
        assert!(!auth_decision("sk-real", Some("sk-re"), true));
        assert!(auth_decision("sk-real", Some("sk-real"), true));
        assert!(auth_decision("sk-real", Some("sk-real"), false));
        // No key configured: loopback works, remote fails closed.
        // (Live serving cannot force a non-loopback peer on arbitrary
        // machines, so the fail-closed rule is pinned here on the exact
        // decision function the middleware uses.)
        assert!(auth_decision("", None, true));
        assert!(auth_decision("", Some("whatever"), true));
        assert!(!auth_decision("", None, false));
        assert!(!auth_decision("", Some("whatever"), false));
    }

    #[test]
    fn constant_time_eq_only_matches_equal_inputs() {
        assert!(constant_time_eq(b"sk-123", b"sk-123"));
        assert!(!constant_time_eq(b"sk-123", b"sk-124"));
        assert!(!constant_time_eq(b"sk-123", b"sk-1234"));
        assert!(!constant_time_eq(b"sk-1234", b"sk-123"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"", b"x"));
    }

    #[test]
    fn router_config_reads_router_api_key() {
        let cfg = RouterConfig::from_value(&cfg_with_key("sk-from-config"));
        assert_eq!(cfg.router_api_key, "sk-from-config");
        let cfg = RouterConfig::from_value(&cfg_with_key(""));
        assert_eq!(cfg.router_api_key, "");
    }
}

#[cfg(test)]
mod evaluator_contract_tests {
    use super::*;
    use axum::routing::get;

    async fn serve(app: AxumRouter) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn reliability_evaluator_requires_residency_or_positive_coordinator_capacity() {
        let app = AxumRouter::new()
            .route("/admin/api/models", get(|| async {
                Json(json!({"models":[{"id":"work","loaded":true}]}))
            }))
            .route("/admin/api/activity", get(|| async {
                Json(json!({"active_models":{
                    "model_memory_used": 4_u64 << 30,
                    "model_memory_max": 32_u64 << 30,
                    "total_active_requests": 1
                }}))
            }));
        let base = serve(app).await;
        let placement = json!({"model":"evaluator", "host":"local", "backend":"omlx",
            "model_id":"judge","memory_gb":2,"gateway_url":format!("{base}/v1"),"control_url":base});
        let ctl = Arc::new(crate::controller::Controller::new(json!({"models":{
            "evaluator":{"memory_gb":2,"placements":[placement]}
        }})));
        let url = serve(crate::controller::make_router(ctl, None)).await;
        let mut cfg = json!({"decisioning_url": format!("{base}/v1"), "decisioning_model":"judge",
            "placements":[placement],"controller_url":url});
        let router = RouterService::new(cfg.clone(), "", 0);
        let router = &router;
        let fits = |v: Value| async move { router.decisioning_fits_without_eviction(&RouterConfig::from_value(&v)).await };
        assert!(!fits(cfg.clone()).await, "busy backend with production state shape");

        let snapshot = |models: Value, busy: Value, probed_at: f64| {
            let mut state = json!({"headroom_gb":2,"models":{"evaluator":{"memory_gb":2,"placements":[placement]}},
                "backends":{"local/omlx":{"models":models,"active_requests":busy,"max_gb":32,"used_gb":4,
                    "probed_at":probed_at}}});
            state["models"]["evaluator"]["placements"][0].as_object_mut().unwrap().remove("gateway_url");
            AxumRouter::new().route("/state", get(move || async move { Json(state) }))
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        cfg["controller_url"] = json!(serve(snapshot(json!([]), json!(0), now)).await);
        assert!(fits(cfg.clone()).await, "probed idle and adequate memory");
        cfg["controller_url"] = json!(serve(snapshot(json!([]), Value::Null, now)).await);
        assert!(!fits(cfg.clone()).await, "unknown activity");
        cfg["controller_url"] = json!(serve(snapshot(json!([{"id":"judge"}]), json!(2), now)).await);
        assert!(fits(cfg.clone()).await, "resident evaluator may be reused");
        let mut unknown = cfg.clone();
        unknown["placements"] = json!([]);
        assert!(!fits(unknown).await, "unresolved identity");
        let mut worker = cfg.clone();
        worker["placements"][0]["coordinator"] = json!(false);
        assert!(!fits(worker).await, "worker-only placement");
        cfg["controller_url"] = json!(serve(snapshot(json!([{"id":"judge"}]), json!(0), now-60.)).await);
        assert!(!fits(cfg.clone()).await, "stale data");
        cfg["controller_url"] = json!(serve(AxumRouter::new().route("/state", get(|| async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Json(json!({}))
        }))).await);
        assert!(!tokio::time::timeout(Duration::from_secs(1), fits(cfg)).await.unwrap());
    }
}
