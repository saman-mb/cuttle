//! Upstream forwarding (issue #33 / #39 / #89 / #131): litellm proxying, SSE
//! and buffered streaming, model-alias canonicalization, cuttle metadata
//! injection, slot-exhaustion detection, and bounded backpressure for
//! slot-exhaustion 429s. Split out of `server.rs`
//! (issue #63); pure move, behavior unchanged.

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::io::Write as _;

use super::RouterService;
use crate::router::scheduler::{ClusterScheduler, LeaseGuard, PlacementKey, ScheduleRequest};
use crate::router::telemetry::{StreamTracker, TelemetryStore};

/// Issue #126: per-forward timeout budget. `request` is the overall
/// wall-clock budget (connect, response headers, and every streamed chunk);
/// `idle` fires when a stream yields no chunk inside the window even if the
/// overall budget remains. Both default to the documented issue values so a
/// config that omits the knobs still cannot pin a slot forever.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ForwardTimeouts {
    pub request: Duration,
    pub idle: Duration,
}

impl Default for ForwardTimeouts {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(300),
            idle: Duration::from_secs(60),
        }
    }
}

impl ForwardTimeouts {
    pub(crate) fn from_millis(request_ms: u64, idle_ms: u64) -> Self {
        Self {
            request: Duration::from_millis(request_ms.max(1)),
            idle: Duration::from_millis(idle_ms.max(1)),
        }
    }
}

/// Issue #126: wait budget for the next upstream chunk: the idle window,
/// clipped to whatever remains of the overall request budget. `None` means
/// the overall budget is already exhausted.
fn chunk_wait(timeouts: ForwardTimeouts, started: Instant) -> Option<Duration> {
    let remaining = timeouts.request.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        None
    } else {
        Some(timeouts.idle.min(remaining))
    }
}

/// Issue #126: phase label for an exhausted overall budget vs. a stalled
/// chunk gap. When the clipped wait consumed the whole remaining budget the
/// timeout is an overall request timeout; otherwise it is an idle timeout.
fn timeout_phase(timeouts: ForwardTimeouts, started: Instant) -> &'static str {
    let remaining = timeouts.request.saturating_sub(started.elapsed());
    if remaining <= timeouts.idle {
        "upstream_request_timeout"
    } else {
        "upstream_idle_timeout"
    }
}

/// Issue #126: same record shape and rotation guard as
/// `RouterService::log_forward_failure`, usable from inside the streaming
/// future where the router borrow cannot travel.
fn record_forward_failure(log_path: &Path, model: &str, phase: &str, error: &str) {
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
    let _ = crate::router::telemetry::rotate_log_if_over_cap(
        log_path,
        crate::router::telemetry::log_cap_bytes(),
    );
    if let Ok(mut fh) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        let _ = writeln!(fh, "{entry}");
    }
}

/// Issue #126: the client-facing 504 for a timed-out forward.
fn timeout_response(phase: &str, detail: &str) -> Response {
    (
        StatusCode::GATEWAY_TIMEOUT,
        Json(json!({ "error": {
            "message": format!("upstream timed out: {detail}"),
            "type": "upstream_timeout",
            "phase": phase,
        } })),
    )
        .into_response()
}

/// Issue #126: terminal error payload emitted into an already-streaming body
/// when the forward times out mid-stream. SSE streams get a `data:` frame so
/// well-behaved clients parse it; buffered streams get the raw JSON object.
fn timeout_event(phase: &str, model: Option<&str>, is_sse: bool) -> Result<Bytes, std::io::Error> {
    let payload = json!({ "error": {
        "message": format!("upstream stream terminated by router {phase}"),
        "type": "upstream_timeout",
        "phase": phase,
        "model": model,
    } });
    let text = match (is_sse, serde_json::to_string(&payload)) {
        (true, Ok(s)) => format!("data: {s}\n\n"),
        (_, Ok(s)) => s,
        (_, Err(_)) => String::from("{\"error\":{\"type\":\"upstream_timeout\"}}"),
    };
    Ok(Bytes::from(text))
}

/// Issue #126: read the live forward-timeout knobs off the router config.
async fn forward_timeouts(router: &RouterService) -> ForwardTimeouts {
    let cfg = router.config.read().await;
    ForwardTimeouts::from_millis(
        cfg.upstream_request_timeout_ms,
        cfg.upstream_idle_timeout_ms,
    )
}

/// Issue #89: context for watching a forwarded request's upstream response
/// for litellm slot-exhaustion errors (429 "all max_parallel_requests slots
/// in use") so wedged placements surface in `/telemetry`.
pub(crate) struct SlotWatch {
    pub(crate) model: String,
    pub(crate) node: String,
    pub(crate) telemetry: Arc<TelemetryStore>,
}

/// Context for a model-routed forward. `requested_model` canonicalizes any
/// deployment alias litellm echoes back (issue #33); `router` is the
/// decision-log target for `forward_failed` records (issue #39).
pub(crate) struct ForwardCtx<'a> {
    requested_model: &'a str,
    router: &'a RouterService,
    /// Issue #126: decision-log target for mid-stream timeout records, which
    /// are written from inside the streaming future (no router borrow there).
    log_path: PathBuf,
}

/// Issue #33: litellm echoes the deployment alias (e.g. `example-model@node-b`)
/// in response `model` fields. The client-facing name is the canonical
/// requested model with any `@host` suffix stripped, so strip the alias off
/// the echoed value. When the echoed field carries no '@' the value passes
/// through unchanged — the common path does no rewriting.
pub(crate) fn canonical_model_name(requested: &str, echoed: &str) -> String {
    if !echoed.contains('@') {
        return echoed.to_string();
    }
    let canonical = match requested.rfind('@') {
        Some(i) => &requested[..i],
        None => requested,
    };
    if canonical.is_empty() {
        // Degenerate empty requested name: fall back to the echoed base.
        match echoed.rfind('@') {
            Some(i) => echoed[..i].to_string(),
            None => echoed.to_string(),
        }
    } else {
        canonical.to_string()
    }
}

/// Issue #33: rewrite a buffered JSON response body's `model` field to the
/// canonical requested name. Returns `None` — pass the bytes through
/// unchanged — when the body is not JSON, has no string `model` field, or
/// the field carries no '@' alias.
fn rewrite_model_alias(bytes: &[u8], requested_model: &str) -> Option<Vec<u8>> {
    let mut parsed: Value = serde_json::from_slice(bytes).ok()?;
    let echoed = parsed.get("model")?.as_str()?;
    if !echoed.contains('@') {
        return None;
    }
    parsed["model"] = json!(canonical_model_name(requested_model, echoed));
    serde_json::to_vec(&parsed).ok()
}

/// Issue #33: per-SSE-line alias rewrite for `data:` chunks. Only a line
/// that starts with `data:`, parses as a JSON object whose `model` field
/// contains '@' is touched; everything else (including `data: [DONE]`) is
/// returned byte-identical.
fn rewrite_sse_line(line: &[u8], requested_model: &str) -> Vec<u8> {
    let Some(rest) = line.strip_prefix(b"data:") else {
        return line.to_vec();
    };
    let payload = rest.trim_ascii();
    if !payload.starts_with(b"{") || !payload.contains(&b'@') {
        return line.to_vec();
    }
    let Ok(mut parsed) = serde_json::from_slice::<Value>(payload) else {
        return line.to_vec();
    };
    let Some(echoed) = parsed.get("model").and_then(|v| v.as_str()) else {
        return line.to_vec();
    };
    if !echoed.contains('@') {
        return line.to_vec();
    }
    parsed["model"] = json!(canonical_model_name(requested_model, echoed));
    match serde_json::to_vec(&parsed) {
        Ok(rewritten) => [b"data: ".to_vec(), rewritten].concat(),
        Err(_) => line.to_vec(),
    }
}

pub(crate) fn inject_cuttle_metadata(
    body: &mut Value,
    upstream_path: &str,
    host: &str,
    backend: Option<&str>,
) {
    if upstream_path == "/v1/messages" || host.is_empty() {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let meta = obj
        .entry("metadata")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Some(meta_obj) = meta.as_object_mut() {
        meta_obj.insert("cuttle_host".into(), json!(host));
        if let Some(b) = backend.filter(|b| !b.is_empty()) {
            meta_obj.insert("cuttle_backend".into(), json!(b));
        }
    }
}

pub(super) fn request_has_vision(body: &Value) -> bool {
    let Some(msgs) = body.get("messages").and_then(|v| v.as_array()) else {
        return false;
    };
    msgs.iter().any(|m| {
        m.get("content")
            .and_then(|c| c.as_array())
            .is_some_and(|parts| {
                parts.iter().any(|p| {
                    matches!(
                        p.get("type").and_then(|t| t.as_str()),
                        Some("image_url" | "image" | "input_image")
                    )
                })
            })
    })
}

pub(super) fn request_has_tools(body: &Value, msgs: &[Value]) -> bool {
    body.get("tools")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
        || msgs.iter().any(|m| {
            m.get("tool_calls")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
                || m.get("content")
                    .and_then(|v| v.as_array())
                    .is_some_and(|parts| {
                        parts
                            .iter()
                            .any(|p| p.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
                    })
        })
}

pub(super) fn apply_pool_thinking_controls(
    body: &mut Value,
    backend: &str,
    thinking_budget: Option<u64>,
    reasoning_effort: Option<&str>,
) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    // A Responses client can send a nested effort as well as the flat
    // chat field. A template may reject either even with a numeric budget.
    let llama = matches!(backend, "llama_swap" | "llama_cpp");
    if thinking_budget.is_some() || reasoning_effort.is_some() {
        if let Some(reasoning) = obj.get_mut("reasoning").and_then(Value::as_object_mut) {
            reasoning.remove("effort");
            if reasoning.is_empty() {
                obj.remove("reasoning");
            }
        }
    }
    if llama && thinking_budget.is_some() {
        obj.remove("reasoning_effort");
    }
    if thinking_budget == Some(0) || reasoning_effort == Some("none") {
        obj.insert("enable_thinking".into(), json!(false));
        if llama {
            obj.remove("reasoning_effort");
            obj.insert("reasoning_budget".into(), json!(0));
        } else {
            obj.insert("reasoning_effort".into(), json!("none"));
        }
        let ctk = obj
            .entry("chat_template_kwargs")
            .or_insert_with(|| json!({}));
        if let Some(m) = ctk.as_object_mut() {
            m.insert("enable_thinking".into(), json!(false));
        }
        return;
    }
    if let Some(budget) = thinking_budget {
        match backend {
            "llama_swap" | "llama_cpp" => {
                obj.insert("reasoning_budget".into(), json!(budget));
                return;
            }
            _ => {
                obj.insert("thinking_budget".into(), json!(budget));
            }
        }
    }
    if let Some(effort) = reasoning_effort {
        obj.insert("reasoning_effort".into(), json!(effort));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn forward_direct_local(
    gateway_url: &str,
    api_key: &str,
    upstream_path: &str,
    req_headers: &HeaderMap,
    body: &Value,
    canonical_model: &str,
    router: &RouterService,
    extra_headers: Option<&[(&str, &str)]>,
    mut tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    mut lease: Option<LeaseGuard>,
) -> Response {
    if !crate::render::host_is_local(gateway_url) {
        return (StatusCode::BAD_REQUEST, "local engine required").into_response();
    }
    let mut gateway = gateway_url.to_string();
    let mut key = api_key.to_string();
    let mut body = body.clone();
    // Issue #126 (merged with #131): the overall request budget bounds the
    // entire backpressure loop — every (re)send, the bounded nap, and the
    // final deferred stream — so a wedged upstream cannot pin the lease.
    let timeouts = forward_timeouts(router).await;
    let started = Instant::now();
    let log_path = router.decision_log_path.clone();
    // Issue #131: hosts this request already saw exhausted or re-routed
    // through; the tried set plus the retry cap bound the backpressure loop.
    let mut tried_hosts: Vec<String> = slot_watch
        .filter(|w| !w.node.is_empty())
        .map(|w| vec![w.node.clone()])
        .unwrap_or_default();
    let mut attempts = 0usize;
    let mut same_target_rechecks = 0usize;
    loop {
        let base = gateway.trim_end_matches('/');
        let suffix = upstream_path.strip_prefix("/v1").unwrap_or(upstream_path);
        let url = if base.ends_with("/v1") {
            format!("{base}{suffix}")
        } else {
            format!("{base}{upstream_path}")
        };
        let mut req = router
            .proxy_client
            .post(&url)
            .header("Content-Type", "application/json");
        if !key.is_empty() {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        if let Some(accept) = req_headers.get("accept").and_then(|v| v.to_str().ok()) {
            req = req.header("accept", accept);
        }
        if let Some(extras) = extra_headers {
            for (k, v) in extras {
                req = req.header(*k, *v);
            }
        }
        // Issue #126: bound each (re)send by the remaining overall budget.
        let remaining = timeouts.request.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            if let Some(l) = lease.as_ref() {
                router.scheduler.record_placement_stall(&l.placement_key());
            }
            if let Some(t) = tracker.take() {
                t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
            }
            record_forward_failure(
                &log_path,
                canonical_model,
                timeout_phase(timeouts, started),
                "upstream did not answer within the overall request budget",
            );
            return timeout_response(
                timeout_phase(timeouts, started),
                "upstream did not answer within the overall request budget",
            );
        }
        let mut sent = match tokio::time::timeout(remaining, req.json(&body).send()).await {
            Ok(res) => res,
            Err(_) => {
                if let Some(l) = lease.as_ref() {
                    router.scheduler.record_placement_stall(&l.placement_key());
                }
                if let Some(t) = tracker.take() {
                    t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
                }
                record_forward_failure(
                    &log_path,
                    canonical_model,
                    "upstream_request_timeout",
                    "upstream did not answer within the overall request budget",
                );
                return timeout_response(
                    "upstream_request_timeout",
                    "upstream did not answer within the overall request budget",
                );
            }
        };
        match probe_slot_exhaustion(&mut sent, extra_headers).await {
            SlotProbe::Defer => {
                let fwd = ForwardCtx {
                    requested_model: canonical_model,
                    router,
                    log_path: log_path.clone(),
                    };
                return stream_upstream_response_timed(
                    sent,
                    extra_headers,
                    tracker.take(),
                    slot_watch,
                    Some(fwd),
                    lease.take(),
                    timeouts,
                    started,
                )
                .await;
            }
            SlotProbe::Buffered(resp) => {
                if let Some(t) = tracker.take() {
                    t.finish(StatusCode::TOO_MANY_REQUESTS.as_u16());
                }
                return resp;
            }
            SlotProbe::Exhausted => {
                if let Some(watch) = slot_watch {
                    watch
                        .telemetry
                        .record_slot_exhausted(&watch.model, &watch.node);
                }
                attempts += 1;
                if attempts > 1 + SLOT_BACKPRESSURE_MAX_RETRIES {
                    break;
                }
                // Re-route first: a sibling placement with a verified free
                // slot beats waiting on the exhausted engine.
                if let Some((next_gateway, next_key)) = try_reroute_direct(
                    router,
                    canonical_model,
                    &mut body,
                    &mut lease,
                    &mut tried_hosts,
                ) {
                    gateway = next_gateway;
                    key = next_key;
                    continue;
                }
                // No sibling capacity: one bounded same-target re-check.
                if same_target_rechecks >= 1 {
                    break;
                }
                same_target_rechecks += 1;
                let remaining = timeouts.request.saturating_sub(started.elapsed());
                let nap = (SLOT_BACKPRESSURE_BACKOFF * attempts as u32)
                    .min(SLOT_BACKPRESSURE_WAIT_CAP)
                    .min(remaining);
                if nap.is_zero() {
                    break;
                }
                tokio::time::sleep(nap).await;
            }
        }
    }
    // Truly exhausted: definitive JSON error, not the raw upstream echo.
    if let Some(t) = tracker.take() {
        t.finish(StatusCode::SERVICE_UNAVAILABLE.as_u16());
    }
    drop(lease);
    slot_exhausted_error(canonical_model, attempts)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward_upstream(
    upstream_path: &str,
    req_headers: &HeaderMap,
    body: &Value,
    router: &RouterService,
    extra_headers: Option<&[(&str, &str)]>,
    mut tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    lease: Option<LeaseGuard>,
) -> Response {
    if !crate::render::host_is_local(&router.litellm_url) {
        return (StatusCode::BAD_REQUEST, "local gateway required").into_response();
    }
    let url = format!("{}{}", router.litellm_url, upstream_path);
    // Issue #33/#39: carry the client's requested model name (the body's
    // value, which may hold a `@host` pin) for alias canonicalization, and
    // the router for `forward_failed` records when the send fails.
    let requested_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // Issue #131: canonical name for the sibling lookup (any `@host` pin off).
    let canonical_model = requested_model
        .rsplit_once('@')
        .map_or_else(|| requested_model.clone(), |(base, _)| base.to_string());
    let mut body = body.clone();
    // Issue #126 (merged with #131): the overall request budget bounds the
    // entire backpressure loop — every (re)send, the bounded nap, and the
    // final deferred stream — so a wedged upstream cannot pin the lease.
    let timeouts = forward_timeouts(router).await;
    let started = Instant::now();
    let log_path = router.decision_log_path.clone();
    // Issue #131: hosts already seen exhausted by this request, so the
    // sibling walk never pings a placement twice.
    let mut exhausted_hosts: Vec<String> = Vec::new();
    if let Some((_, host)) = requested_model.rsplit_once('@') {
        if !host.is_empty() {
            exhausted_hosts.push(host.to_string());
        }
    }
    if let Some(watch) = slot_watch {
        if !watch.node.is_empty() && !exhausted_hosts.contains(&watch.node) {
            exhausted_hosts.push(watch.node.clone());
        }
    }
    let mut attempts = 0usize;
    let mut same_target_rechecks = 0usize;
    loop {
        let mut req = router
            .proxy_client
            .post(&url)
            .header("Content-Type", "application/json");
        for h in [
            "authorization",
            "x-api-key",
            "anthropic-version",
            "anthropic-beta",
            "accept",
        ] {
            if let Some(val) = req_headers.get(h).and_then(|v| v.to_str().ok()) {
                req = req.header(h, val);
            }
        }
        if let Some(extras) = extra_headers {
            for (k, v) in extras {
                req = req.header(*k, *v);
            }
        }
        // Issue #126: bound each (re)send by the remaining overall budget.
        let remaining = timeouts.request.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            if let Some(l) = lease.as_ref() {
                router.scheduler.record_placement_stall(&l.placement_key());
            }
            if let Some(t) = tracker.take() {
                t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
            }
            record_forward_failure(
                &log_path,
                &canonical_model,
                timeout_phase(timeouts, started),
                "upstream did not answer within the overall request budget",
            );
            return timeout_response(
                timeout_phase(timeouts, started),
                "upstream did not answer within the overall request budget",
            );
        }
        let mut sent = match tokio::time::timeout(remaining, req.json(&body).send()).await {
            Ok(res) => res,
            Err(_) => {
                if let Some(l) = lease.as_ref() {
                    router.scheduler.record_placement_stall(&l.placement_key());
                }
                if let Some(t) = tracker.take() {
                    t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
                }
                record_forward_failure(
                    &log_path,
                    &canonical_model,
                    "upstream_request_timeout",
                    "upstream did not answer within the overall request budget",
                );
                return timeout_response(
                    "upstream_request_timeout",
                    "upstream did not answer within the overall request budget",
                );
            }
        };
        match probe_slot_exhaustion(&mut sent, extra_headers).await {
            SlotProbe::Defer => {
                let fwd = ForwardCtx {
                    requested_model: &requested_model,
                    router,
                    log_path: log_path.clone(),
                    };
                return stream_upstream_response_timed(
                    sent,
                    extra_headers,
                    tracker.take(),
                    slot_watch,
                    Some(fwd),
                    lease,
                    timeouts,
                    started,
                )
                .await;
            }
            SlotProbe::Buffered(resp) => {
                if let Some(t) = tracker.take() {
                    t.finish(StatusCode::TOO_MANY_REQUESTS.as_u16());
                }
                return resp;
            }
            SlotProbe::Exhausted => {
                if let Some(watch) = slot_watch {
                    watch
                        .telemetry
                        .record_slot_exhausted(&watch.model, &watch.node);
                }
                attempts += 1;
                if attempts > 1 + SLOT_BACKPRESSURE_MAX_RETRIES {
                    break;
                }
                // Re-route first: re-pin the body model onto the least-loaded
                // sibling host of the same model, when one is declared.
                let mut rerouted = false;
                if !canonical_model.is_empty() {
                    let cfg = router.config.read().await.clone();
                    if let Some(pin) =
                        next_sibling_pin(&cfg, &router.telemetry, &canonical_model, &exhausted_hosts)
                    {
                        if let Some(hosts) = cfg.model_hosts.get(&canonical_model) {
                            let host = match pin.strip_prefix(&format!("{canonical_model}@")) {
                                Some(h) => h.to_string(),
                                None => hosts.first().cloned().unwrap_or_default(),
                            };
                            if !host.is_empty() && !exhausted_hosts.contains(&host) {
                                exhausted_hosts.push(host);
                            }
                        }
                        body["model"] = json!(pin);
                        rerouted = true;
                    }
                }
                if rerouted {
                    continue;
                }
                // No sibling capacity: one bounded same-target re-check.
                if same_target_rechecks >= 1 {
                    break;
                }
                same_target_rechecks += 1;
                let remaining = timeouts.request.saturating_sub(started.elapsed());
                let nap = (SLOT_BACKPRESSURE_BACKOFF * attempts as u32)
                    .min(SLOT_BACKPRESSURE_WAIT_CAP)
                    .min(remaining);
                if nap.is_zero() {
                    break;
                }
                tokio::time::sleep(nap).await;
            }
        }
    }
    // Truly exhausted: definitive JSON error, not the raw upstream echo.
    if let Some(t) = tracker.take() {
        t.finish(StatusCode::SERVICE_UNAVAILABLE.as_u16());
    }
    slot_exhausted_error(&canonical_model, attempts)
}
const SLOT_EXHAUSTED_MARKER: &str = "max_parallel_requests slots";
const SLOT_EXHAUSTED_PEEK_LIMIT: usize = 64 * 1024;

/// Legacy entry point (router-internal passthrough): forward with the
/// default issue #126 budget.
/// Issue #131: a slot-exhaustion 429 may be retried at most this many extra
/// times (re-route to a sibling placement first; re-check the same target
/// only once). The budget plus the sibling set bounds every backpressure
/// loop — there is no unbounded wait path.
const SLOT_BACKPRESSURE_MAX_RETRIES: usize = 2;
/// Issue #131: linear backoff step for same-target re-checks, capped so the
/// total added latency stays bounded (100ms + 200ms worst case).
const SLOT_BACKPRESSURE_BACKOFF: Duration = Duration::from_millis(100);
const SLOT_BACKPRESSURE_WAIT_CAP: Duration = Duration::from_millis(200);

/// Issue #131: when every placement is slot-exhausted the client gets a
/// definitive cuttle JSON error — never a raw upstream echo.
fn slot_exhausted_error(model: &str, attempts: usize) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("retry-after", "2")],
        Json(json!({
            "error": {
                "message": format!(
                    "no capacity for '{model}': placements slot-exhausted after {attempts} attempt(s)"
                ),
                "type": "capacity_exhausted",
            }
        })),
    )
        .into_response()
}

/// Rebuild a buffered upstream response without hop-by-hop headers; shared
/// by the 429 passthrough path and the probe helper.
fn buffered_upstream_response(
    buf: Vec<u8>,
    status: StatusCode,
    upstream_headers: &HeaderMap,
    extra_headers: Option<&[(&str, &str)]>,
) -> Response {
    let mut resp = Response::new(Body::from(buf));
    *resp.status_mut() = status;
    for (k, v) in upstream_headers {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "transfer-encoding" | "content-encoding" | "content-length"
        ) {
            continue;
        }
        resp.headers_mut().append(k.clone(), v.clone());
    }
    if let Some(extras) = extra_headers {
        for (k, v) in extras {
            if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                resp.headers_mut().insert(hn, hv);
            }
        }
    }
    resp
}

/// Issue #131: outcome of peeking a freshly-sent forward for a litellm
/// slot-exhaustion 429. Only 429 non-SSE bodies are buffered; every other
/// response defers untouched to `stream_upstream_response`.
enum SlotProbe {
    /// Not a slot-exhaustion 429: hand the response back untouched.
    Defer,
    /// 429 carrying the slot-exhaustion marker; the caller may re-route or
    /// give up with the definitive error.
    Exhausted,
    /// 429 without the marker: a ready passthrough. Never blindly retried.
    Buffered(Response),
}

async fn probe_slot_exhaustion(
    sent: &mut Result<reqwest::Response, reqwest::Error>,
    extra_headers: Option<&[(&str, &str)]>,
) -> SlotProbe {
    let Ok(resp) = sent.as_mut() else {
        return SlotProbe::Defer;
    };
    if resp.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
        return SlotProbe::Defer;
    }
    let is_sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
    if is_sse {
        return SlotProbe::Defer;
    }
    let mut buf = Vec::new();
    let mut capped = false;
    while let Some(chunk) = resp.chunk().await.unwrap_or(None) {
        buf.extend_from_slice(&chunk);
        if buf.len() > SLOT_EXHAUSTED_PEEK_LIMIT {
            capped = true;
            break;
        }
    }
    let headers = resp.headers().clone();
    let hit = !capped
        && buf
            .windows(SLOT_EXHAUSTED_MARKER.len())
            .any(|w| w.eq_ignore_ascii_case(SLOT_EXHAUSTED_MARKER.as_bytes()));
    if hit {
        return SlotProbe::Exhausted;
    }
    let status =
        StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::TOO_MANY_REQUESTS);
    SlotProbe::Buffered(buffered_upstream_response(buf, status, &headers, extra_headers))
}

/// Issue #131: next litellm deployment pin for `model` — a declared sibling
/// host that is neither exhausted nor already tried, least-loaded first and
/// never a wedged placement. `None` when the model is single-host or every
/// sibling has been tried for this request.
fn next_sibling_pin(
    cfg: &super::RouterConfig,
    telemetry: &TelemetryStore,
    model: &str,
    exhausted_hosts: &[String],
) -> Option<String> {
    let hosts = cfg.model_hosts.get(model)?;
    let active = telemetry.active_by_node();
    let wedged = telemetry.wedged_set();
    let mut candidates: Vec<(u64, &String)> = hosts
        .iter()
        .filter(|h| {
            !exhausted_hosts.contains(h)
                && !wedged.contains(&(model.to_string(), (*h).clone()))
        })
        .map(|h| (active.get(h.as_str()).copied().unwrap_or(0), h))
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let (_, host) = *candidates.first()?;
    Some(RouterService::pinned_name(cfg, model, Some(host)))
}

/// Issue #131: re-route a direct local forward to a sibling placement. Asks
/// the scheduler for the best candidate for `model` (its ETC score already
/// accounts for the exhausted host's active leases), verifies the candidate
/// still has a free slot via `reserve_approved`, and swaps in the new
/// gateway, key and lease. Returns false when no sibling has capacity — the
/// caller then falls back to a single bounded same-target re-check.
fn try_reroute_direct(
    router: &RouterService,
    model: &str,
    body: &mut Value,
    lease: &mut Option<LeaseGuard>,
    tried_hosts: &mut Vec<String>,
) -> Option<(String, String)> {
    if model.is_empty() {
        return None;
    }
    let req = ScheduleRequest {
        explicit_model: Some(model.to_string()),
        ..Default::default()
    };
    let preview = router
        .scheduler
        .preview_pool(
            &req,
            &router.telemetry.measured_tps_map(),
            &router.telemetry.wedged_set(),
        )?;
    if tried_hosts.contains(&preview.host) || preview.gateway_url.is_empty() {
        return None;
    }
    if !crate::render::host_is_local(&preview.gateway_url) {
        return None;
    }
    let snap = super::handlers::telemetry_snapshot(&router.telemetry);
    let (decision, guard) = router
        .scheduler
        .reserve_approved(&req, &snap, Some(&preview.host), Some(&preview.backend), 0)?;
    tried_hosts.push(decision.host.clone());
    let served_model = if decision.model_id.is_empty() {
        decision.model.clone()
    } else {
        decision.model_id.clone()
    };
    body["model"] = json!(served_model);
    // Swapping the guard drops the old lease, freeing the exhausted slot.
    *lease = Some(guard);
    Some((decision.gateway_url, decision.api_key))
}

pub(crate) async fn stream_upstream_response(
    upstream_res: Result<reqwest::Response, reqwest::Error>,
    extra_headers: Option<&[(&str, &str)]>,
    tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    fwd: Option<ForwardCtx<'_>>,
    lease: Option<LeaseGuard>,
) -> Response {
    stream_upstream_response_timed(
        upstream_res,
        extra_headers,
        tracker,
        slot_watch,
        fwd,
        lease,
        ForwardTimeouts::default(),
        Instant::now(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_upstream_response_timed(
    upstream_res: Result<reqwest::Response, reqwest::Error>,
    extra_headers: Option<&[(&str, &str)]>,
    mut tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    fwd: Option<ForwardCtx<'_>>,
    lease: Option<LeaseGuard>,
    timeouts: ForwardTimeouts,
    started: Instant,
) -> Response {
    let lease_info: Option<(Arc<ClusterScheduler>, PlacementKey)> =
        lease.as_ref().map(|l| (l.scheduler_arc(), l.placement_key()));
    let mut upstream = match upstream_res {
        Ok(r) => r,
        Err(e) => {
            if let Some(t) = tracker.take() {
                t.finish(StatusCode::BAD_GATEWAY.as_u16());
            }
            // Issue #39: the forward never reached litellm; record it in the
            // decision log before answering 502.
            if let Some(fwd) = &fwd {
                fwd.router.log_forward_failure(
                    fwd.requested_model,
                    "upstream_connect",
                    &format!("{e}"),
                );
            }
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": { "message": format!("upstream error: {e}") } })),
            )
                .into_response();
        }
    };
    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let is_sse = upstream
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
    if let Some(t) = tracker.as_mut() {
        t.set_sse(is_sse);
        t.set_upstream_status(status.as_u16());
    }
    // Issue #89/#131: litellm signals a wedged deployment with 429 plus a
    // slot-exhaustion error body. Buffer that small JSON error, record the
    // event, and answer with the definitive cuttle error (the forwarders
    // already ran their bounded backpressure before reaching here — this is
    // the give-up shape). A 429 without the marker still passes through
    // unchanged: those are never blindly retried.
    if status == StatusCode::TOO_MANY_REQUESTS && !is_sse {
        let mut buf = Vec::new();
        let mut capped = false;
        let mut stalled = false;
        loop {
            // Issue #126: even the small slot-exhaustion error body can
            // stall; bound it with the same idle/overall budget.
            let Some(wait) = chunk_wait(timeouts, started) else {
                stalled = true;
                break;
            };
            match tokio::time::timeout(wait, upstream.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    buf.extend_from_slice(&chunk);
                    if buf.len() > SLOT_EXHAUSTED_PEEK_LIMIT {
                        capped = true;
                        break;
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) => break,
                Err(_) => {
                    stalled = true;
                    break;
                }
            }
        }
        if stalled {
            if let Some((sched, key)) = &lease_info {
                sched.record_placement_stall(key);
            }
            if let Some(t) = tracker.take() {
                t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
            }
            let phase = timeout_phase(timeouts, started);
            if let Some(fwd) = &fwd {
                record_forward_failure(
                    &fwd.log_path,
                    fwd.requested_model,
                    phase,
                    "upstream stalled while returning a slot-exhaustion error",
                );
            }
            // The lease (if any) drops here and the slot is released.
            return timeout_response(phase, "upstream stalled while answering");
        }
        let hit = !capped
            && buf
                .windows(SLOT_EXHAUSTED_MARKER.len())
                .any(|w| w.eq_ignore_ascii_case(SLOT_EXHAUSTED_MARKER.as_bytes()));
        if hit {
            if let Some(watch) = slot_watch {
                watch
                    .telemetry
                    .record_slot_exhausted(&watch.model, &watch.node);
            }
            if let Some(t) = tracker.take() {
                t.finish(StatusCode::SERVICE_UNAVAILABLE.as_u16());
            }
            let model = fwd.map(|f| f.requested_model).unwrap_or("");
            return slot_exhausted_error(model, 1);
        }
        let headers = upstream.headers().clone();
        return buffered_upstream_response(buf, status, &headers, extra_headers);
    }
    // Issue #33: buffer the non-streaming response so a deployment alias
    // echoed in the `model` field can be rewritten to the canonical
    // requested name. Content-Length is recomputed from the new bytes;
    // bodies without an alias pass through unchanged.
    if !is_sse {
        if let Some(fwd) = &fwd {
            let mut buf = Vec::new();
            let mut stalled = false;
            loop {
                // Issue #126: a buffered upstream that stops mid-body (or
                // never starts) must not pin the lease forever.
                let Some(wait) = chunk_wait(timeouts, started) else {
                    stalled = true;
                    break;
                };
                match tokio::time::timeout(wait, upstream.chunk()).await {
                    Ok(Ok(Some(chunk))) => buf.extend_from_slice(&chunk),
                    Ok(Ok(None)) | Ok(Err(_)) => break,
                    Err(_) => {
                        stalled = true;
                        break;
                    }
                }
            }
            if stalled {
                if buf.is_empty() {
                    if let Some((sched, key)) = &lease_info {
                        sched.record_placement_stall(key);
                    }
                }
                if let Some(t) = tracker.take() {
                    t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
                }
                let phase = timeout_phase(timeouts, started);
                record_forward_failure(
                    &fwd.log_path,
                    fwd.requested_model,
                    phase,
                    "upstream stalled while returning a buffered response",
                );
                // The lease (if any) drops here and the slot is released.
                return timeout_response(phase, "upstream stalled before completing the response");
            }
            if status.is_success() {
                if let Some((sched, key)) = &lease_info {
                    sched.record_placement_progress(key, 1);
                }
            }
            if let Some(t) = tracker.take() {
                t.finish(status.as_u16());
            }
            let rewritten = rewrite_model_alias(&buf, fwd.requested_model);
            let body_len = rewritten.as_ref().map_or(buf.len(), |b| b.len());
            let mut resp = Response::new(match rewritten {
                Some(bytes) => Body::from(bytes),
                None => Body::from(buf),
            });
            *resp.status_mut() = status;
            for (k, v) in upstream.headers() {
                let lower = k.as_str().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "transfer-encoding" | "content-encoding" | "content-length"
                ) {
                    continue;
                }
                resp.headers_mut().append(k.clone(), v.clone());
            }
            if let Some(extras) = extra_headers {
                for (k, v) in extras {
                    if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                        resp.headers_mut().insert(hn, hv);
                    }
                }
            }
            resp.headers_mut().insert(
                HeaderName::from_static("content-length"),
                HeaderValue::from(body_len),
            );
            return resp;
        }
    }
    let mut resp_headers = HeaderMap::new();
    for (k, v) in upstream.headers() {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "transfer-encoding" | "content-encoding" | "content-length"
        ) {
            continue;
        }
        resp_headers.append(k.clone(), v.clone());
    }
    if let Some(extras) = extra_headers {
        for (k, v) in extras {
            if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                resp_headers.insert(hn, hv);
            }
        }
    }
    let status_u16 = status.as_u16();
    // Issue #33: when a canonical name is known, SSE chunks are re-framed on
    // newline boundaries so a `model` alias split across chunks still gets
    // rewritten; the carry buffer stays empty (zero work) without one.
    let requested_model = fwd.as_ref().map(|f| f.requested_model.to_string());
    // Issue #126: the decision-log target and SSE flag travel with the
    // stream so a mid-stream timeout can record the failure and emit a
    // terminal error frame; the lease rides in the state and is released
    // when the stream ends or is dropped.
    let log_path = fwd.as_ref().map(|f| f.log_path.clone());
    let stream = futures_util::stream::unfold(
        (
            upstream.bytes_stream(),
            tracker,
            status_u16,
            Vec::new(),
            requested_model,
            lease,
            lease_info,
            false,
            timeouts,
            started,
            log_path,
            is_sse,
            false,
        ),
        |(
            mut inner,
            mut trk,
            st,
            mut carry,
            model,
            lease,
            lease_info,
            mut saw_progress,
            timeouts,
            started,
            log_path,
            is_sse,
            terminated,
        )| async move {
            // Issue #126: after a timeout frame the stream is done — the
            // underlying upstream never yields again, so end instead of
            // emitting a frame per poll.
            if terminated {
                return None;
            }
            // Issue #126: per-chunk idle timeout clipped to the remaining
            // overall budget. On expiry, terminate the stream, drop the
            // lease, and emit a terminal error frame.
            let remaining = timeouts.request.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                if !saw_progress {
                    if let Some((sched, key)) = &lease_info {
                        sched.record_placement_stall(key);
                    }
                }
                let phase = timeout_phase(timeouts, started);
                if let Some(t) = trk.take() {
                    t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
                }
                if let Some(p) = &log_path {
                    record_forward_failure(
                        p,
                        model.as_deref().unwrap_or(""),
                        phase,
                        "overall request budget exhausted while streaming",
                    );
                }
                let tail: Result<Bytes, std::io::Error> =
                    Ok(timeout_event(phase, model.as_deref(), is_sse).unwrap_or_default());
                return Some((tail, (inner, trk, st, carry, model, None, lease_info, saw_progress, timeouts, started, log_path, is_sse, true)));
            }
            let wait = timeouts.idle.min(remaining);
            let next = match tokio::time::timeout(wait, inner.next()).await {
                Ok(item) => item,
                Err(_) => {
                    if !saw_progress {
                        if let Some((sched, key)) = &lease_info {
                            sched.record_placement_stall(key);
                        }
                    }
                    let phase = timeout_phase(timeouts, started);
                    if let Some(t) = trk.take() {
                        t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
                    }
                    if let Some(p) = &log_path {
                        record_forward_failure(
                            p,
                            model.as_deref().unwrap_or(""),
                            phase,
                            "upstream yielded no chunk within the idle window",
                        );
                    }
                    let tail: Result<Bytes, std::io::Error> =
                        Ok(timeout_event(phase, model.as_deref(), is_sse).unwrap_or_default());
                    // lease intentionally dropped here: slot released.
                    return Some((tail, (inner, trk, st, carry, model, None, lease_info, saw_progress, timeouts, started, log_path, is_sse, true)));
                }
            };
            match next {
                Some(Ok(bytes)) => {
                    if !bytes.is_empty() && !saw_progress && (200..300).contains(&st) {
                        saw_progress = true;
                        if let Some((sched, key)) = &lease_info {
                            sched.record_placement_progress(key, 1);
                        }
                    }
                    if let Some(t) = trk.as_mut() {
                        t.on_chunk(&bytes);
                    }
                    if trk.as_ref().is_some_and(|t| t.saw_done()) {
                        if let Some(t) = trk.take() {
                            t.finish(st);
                        }
                    }
                    let out = match model.as_deref() {
                        None => bytes,
                        Some(m) => {
                            carry.extend_from_slice(&bytes);
                            let mut out = Vec::new();
                            let mut start = 0usize;
                            for (i, b) in carry.iter().enumerate() {
                                if *b == b'\n' {
                                    out.extend_from_slice(&rewrite_sse_line(&carry[start..i], m));
                                    out.push(b'\n');
                                    start = i + 1;
                                }
                            }
                            carry.drain(..start);
                            Bytes::from(out)
                        }
                    };
                    Some((Ok::<_, std::io::Error>(out), (inner, trk, st, carry, model, lease, lease_info, saw_progress, timeouts, started, log_path, is_sse, terminated)))
                }
                Some(Err(e)) => {
                    if let Some(t) = trk.take() {
                        t.finish(StatusCode::BAD_GATEWAY.as_u16());
                    }
                    Some((Err(std::io::Error::other(e)), (inner, None, st, carry, model, lease, lease_info, saw_progress, timeouts, started, log_path, is_sse, terminated)))
                }
                None => {
                    if let Some(t) = trk.take() {
                        t.finish(st);
                    }
                    // Flush a trailing partial line (no final newline).
                    if !carry.is_empty() {
                        let tail = std::mem::take(&mut carry);
                        let line = match model.as_deref() {
                            Some(m) => rewrite_sse_line(&tail, m),
                            None => tail,
                        };
                        return Some((Ok::<_, std::io::Error>(Bytes::from(line)), (inner, trk, st, carry, model, lease, lease_info, saw_progress, timeouts, started, log_path, is_sse, terminated)));
                    }
                    None
                }
            }
        },
    );
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = status;
    *resp.headers_mut() = resp_headers;
    resp
}

#[cfg(test)]
mod worker_reasoning_tests {
    use super::*;

    #[test]
    fn worker_budget_supersedes_unsupported_effort_on_responses() {
        for backend in ["llama_swap", "llama_cpp"] {
            let mut body = json!({"input":"task","reasoning":{"effort":"medium","summary":"auto"},"reasoning_effort":"medium"});
            apply_pool_thinking_controls(&mut body, backend, Some(8192), Some("medium"));
            assert_eq!(body["reasoning_budget"], 8192);
            assert!(body.get("reasoning_effort").is_none());
            assert_eq!(body["reasoning"], json!({"summary":"auto"}));
        }
    }
}

#[cfg(test)]
mod issue131_tests {
    //! Issue #131: a 429 slot-exhaustion is handled with bounded
    //! backpressure — re-route to a free sibling placement, at most one
    //! capped same-target re-check, and a definitive JSON error when every
    //! path is exhausted. Non-slot-exhaustion 429s are never retried.
    use super::*;
    use axum::routing::post;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    fn slot_exhausted() -> Response {
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": {
                    "message": "litellm.RateLimitError: all max_parallel_requests slots in use",
                    "type": "rate_limit_error",
                }
            })),
        )
            .into_response()
    }

    async fn serve(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    fn placement(host: &str, gateway_url: &str) -> Value {
        json!({
            "model": "m", "host": host, "backend": "llama_cpp", "model_id": "m",
            "max_parallel": 1, "context": 8192, "memory_gb": 16,
            "family": "test", "gateway_url": gateway_url, "api_key": "",
        })
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn direct_forward_reroutes_to_free_sibling_on_slot_exhaustion() {
        let hits_a = Arc::new(AtomicUsize::new(0));
        let hits_b = Arc::new(AtomicUsize::new(0));
        let url_a = {
            let c = Arc::clone(&hits_a);
            serve(Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    async { slot_exhausted() }
                }),
            ))
            .await
        };
        let url_b = {
            let c = Arc::clone(&hits_b);
            serve(Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    async {
                        (
                            StatusCode::OK,
                            Json(json!({"model": "m", "choices": []})),
                        )
                            .into_response()
                    }
                }),
            ))
            .await
        };
        let router = RouterService::new(
            json!({"placements": [placement("hostA", &url_a), placement("hostB", &url_b)]}),
            "http://127.0.0.1:1/v1",
            0,
        );
        // Hold a lease on hostA exactly as the pool path does, so the
        // scheduler sees hostA saturated and hostB free.
        let snap = super::super::handlers::telemetry_snapshot(&router.telemetry);
        let req = ScheduleRequest {
            explicit_model: Some("m".to_string()),
            ..Default::default()
        };
        let lease = router
            .scheduler
            .reserve_approved(&req, &snap, Some("hostA"), None, 0)
            .map(|(_, g)| g);
        assert!(lease.is_some(), "test precondition: hostA lease");
        let watch = SlotWatch {
            model: "m".into(),
            node: "hostA".into(),
            telemetry: Arc::clone(&router.telemetry),
        };
        let body = json!({"model": "m", "messages": []});
        let resp = forward_direct_local(
            &url_a,
            "",
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            "m",
            &router,
            None,
            None,
            Some(&watch),
            lease,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_json(resp).await["model"], "m");
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn direct_forward_without_capacity_returns_definitive_error_bounded() {
        let hits = Arc::new(AtomicUsize::new(0));
        let url = {
            let c = Arc::clone(&hits);
            serve(Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    async { slot_exhausted() }
                }),
            ))
            .await
        };
        let router = RouterService::new(
            json!({"placements": [placement("hostA", &url)]}),
            "http://127.0.0.1:1/v1",
            0,
        );
        let watch = SlotWatch {
            model: "m".into(),
            node: "hostA".into(),
            telemetry: Arc::clone(&router.telemetry),
        };
        let body = json!({"model": "m", "messages": []});
        let resp = forward_direct_local(
            &url,
            "",
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            "m",
            &router,
            None,
            None,
            Some(&watch),
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers().get("retry-after").and_then(|v| v.to_str().ok()),
            Some("2")
        );
        let parsed = body_json(resp).await;
        assert_eq!(parsed["error"]["type"], "capacity_exhausted");
        // Definitive cuttle error, never a raw upstream echo.
        let text = parsed.to_string();
        assert!(!text.contains("max_parallel_requests slots"));
        // Bounded: one initial send plus one capped same-target re-check.
        let n = hits.load(Ordering::SeqCst);
        assert!((2..=3).contains(&n), "attempts must stay bounded, got {n}");
    }

    #[tokio::test]
    async fn non_exhaustion_429_passes_through_without_retry() {
        let hits = Arc::new(AtomicUsize::new(0));
        let url = {
            let c = Arc::clone(&hits);
            serve(Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    async {
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({"error": {"message": "global rate limit", "type": "rate_limit_error"}})),
                        )
                            .into_response()
                    }
                }),
            ))
            .await
        };
        let router = RouterService::new(json!({}), &url, 0);
        let body = json!({"model": "m", "messages": []});
        let resp = forward_upstream(
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            &router,
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let parsed = body_json(resp).await;
        assert_eq!(parsed["error"]["message"], "global rate limit");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn upstream_forward_reroutes_to_sibling_host_pin() {
        let hits = Arc::new(AtomicUsize::new(0));
        let saw_pinned = Arc::new(AtomicUsize::new(0));
        let url = {
            let (h, p) = (Arc::clone(&hits), Arc::clone(&saw_pinned));
            serve(Router::new().route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let (h, p) = (Arc::clone(&h), Arc::clone(&p));
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        if body.get("model").and_then(|v| v.as_str()) == Some("m@hostB") {
                            p.fetch_add(1, Ordering::SeqCst);
                            (
                                StatusCode::OK,
                                Json(json!({"model": "m@hostB", "choices": []})),
                            )
                                .into_response()
                        } else {
                            slot_exhausted()
                        }
                    }
                }),
            ))
            .await
        };
        let router = RouterService::new(
            json!({"model_hosts": {"m": ["hostA", "hostB"]}}),
            &url,
            0,
        );
        let watch = SlotWatch {
            model: "m".into(),
            node: "hostA".into(),
            telemetry: Arc::clone(&router.telemetry),
        };
        let body = json!({"model": "m", "messages": []});
        let resp = forward_upstream(
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            &router,
            None,
            None,
            Some(&watch),
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        // Alias echo is canonicalized back to the requested name.
        assert_eq!(body_json(resp).await["model"], "m");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(saw_pinned.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn upstream_forward_single_host_exhaustion_gives_definitive_error() {
        let hits = Arc::new(AtomicUsize::new(0));
        let url = {
            let c = Arc::clone(&hits);
            serve(Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    async { slot_exhausted() }
                }),
            ))
            .await
        };
        let router = RouterService::new(json!({}), &url, 0);
        let watch = SlotWatch {
            model: "m".into(),
            node: "hostA".into(),
            telemetry: Arc::clone(&router.telemetry),
        };
        let body = json!({"model": "m", "messages": []});
        let resp = forward_upstream(
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            &router,
            None,
            None,
            Some(&watch),
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let parsed = body_json(resp).await;
        assert_eq!(parsed["error"]["type"], "capacity_exhausted");
        assert!(!parsed.to_string().contains("max_parallel_requests"));
        let n = hits.load(Ordering::SeqCst);
        assert!((2..=3).contains(&n), "attempts must stay bounded, got {n}");
    }
}
