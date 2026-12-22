//! Upstream forwarding (issue #33 / #39 / #89 / #131): litellm proxying, SSE
//! and buffered streaming, model-alias canonicalization, cuttle metadata
//! injection, slot-exhaustion detection, and bounded backpressure for
//! slot-exhaustion 429s. Split out of `server.rs`
//! (issue #63); pure move, behavior unchanged.

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
#[cfg(test)]
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::io::Write as _;

use super::RouterService;
use crate::router::scheduler::{
    ClusterScheduler, LeaseDecision, LeaseGuard, PlacementKey, ScheduleRequest,
};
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

/// Every body read, including a slot rejection, shares the same deadline.
/// Classify the timeout before waiting so the elapsed idle window cannot
/// turn an idle timeout into an overall one.
async fn read_chunk(
    upstream: &mut reqwest::Response,
    timeouts: ForwardTimeouts,
    started: Instant,
) -> Result<Option<Bytes>, &'static str> {
    let remaining = timeouts.request.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err("upstream_request_timeout");
    }
    let phase = if remaining <= timeouts.idle {
        "upstream_request_timeout"
    } else {
        "upstream_idle_timeout"
    };
    tokio::time::timeout(remaining.min(timeouts.idle), upstream.chunk())
        .await
        .map_err(|_| phase)?
        .map_err(|_| "upstream_read_error")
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
fn rewrite_model_alias(mut parsed: Value, requested_model: &str) -> Option<Vec<u8>> {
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
    let image = |p: &Value| {
        matches!(
            p["type"].as_str(),
            Some("image_url" | "image" | "input_image")
        )
    };
    ["messages", "input"].iter().any(|key| {
        body[*key].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                image(message)
                    || message["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(image))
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

/// Each retry is a fresh admission under the same policy. Nothing after
/// sending the response to the caller can enter this loop.
#[allow(clippy::too_many_arguments)]
pub(super) async fn forward_scheduled(
    router: &RouterService,
    path: &str,
    headers: &HeaderMap,
    body: &Value,
    request: &ScheduleRequest,
    mut reservation: (LeaseDecision, LeaseGuard),
    worker: Option<String>,
    tier: Option<String>,
) -> Response {
    let started = Instant::now();
    let cfg = router.config.read().await.clone();
    let timeouts = ForwardTimeouts::from_millis(
        cfg.upstream_request_timeout_ms,
        cfg.upstream_idle_timeout_ms,
    );
    let policy = ScheduleRequest {
        explicit_model: Some(reservation.0.model.clone()),
        ..request.clone()
    };
    let mut exhausted = Vec::new();
    loop {
        let (decision, guard) = reservation;
        let direct = tier.is_none()
            && cfg.direct_local_proxy
            && !decision.gateway_url.is_empty()
            && matches!(path, "/v1/chat/completions" | "/v1/responses");
        // A downstream proxy may apply its own fallback policy. Only an
        // explicitly bound engine can prove a host-specific completion.
        if request.required_host.is_some() && !direct {
            return (StatusCode::CONFLICT, Json(json!({"error":{
                "type":"host_verification_unavailable",
                "message":"Host verification requires direct forwarding to a configured engine"
            }}))).into_response();
        }
        let watch = SlotWatch {
            model: decision.model.clone(),
            node: decision.host.clone(),
            telemetry: Arc::clone(&router.telemetry),
        };
        let mut tracker = router.telemetry.begin_worker_stream(
            decision.model.clone(),
            decision.host.clone(),
            tier.clone(),
            worker.clone(),
            Some((&decision.backend, decision.lease_id)),
        );
        tracker.set_session_key(policy.session_key.clone());
        let etc = decision.etc_ms.to_string();
        let queued = decision.queued_ms.to_string();
        let mut extras = vec![
            ("x-served-model", decision.model.as_str()),
            ("x-cuttle-host", decision.host.as_str()),
            ("x-cuttle-backend", decision.backend.as_str()),
            ("x-cuttle-etc-ms", etc.as_str()),
            ("x-cuttle-queued-ms", queued.as_str()),
        ];
        if !decision.pool.is_empty() {
            extras.push(("x-cuttle-pool", &decision.pool));
        }
        if let Some(from) = decision.migrated_from.as_deref() {
            extras.push(("x-cuttle-migrated-from", from));
        }
        let mut payload = body.clone();
        apply_pool_thinking_controls(
            &mut payload,
            &decision.backend,
            decision.thinking_budget,
            decision.reasoning_effort.as_deref(),
        );
        if direct {
            router.counters.lock().unwrap().direct_local += 1;
            extras.push(("x-cuttle-direct", "true"));
            payload["model"] = json!(decision.model_id);
        } else {
            payload["model"] = json!(RouterService::pinned_name(
                &cfg,
                &decision.model,
                Some(&decision.host)
            ));
            inject_cuttle_metadata(&mut payload, path, &decision.host, Some(&decision.backend));
            if path != "/v1/messages" && !decision.pool.is_empty() {
                if let Some(meta) = payload.get_mut("metadata").and_then(Value::as_object_mut) {
                    meta.insert("cuttle_pool".into(), json!(decision.pool));
                    meta.insert("cuttle_model".into(), json!(decision.model));
                    meta.insert("cuttle_etc_ms".into(), json!(decision.etc_ms));
                }
            }
        }
        let response = send_attempt(
            router,
            path,
            headers,
            &payload,
            &decision.model,
            direct.then_some(&decision),
            Some(&extras),
            Some(tracker),
            Some(&watch),
            Some(guard),
            timeouts,
            started,
        )
        .await;
        if response.extensions().get::<Exhausted>().is_none() {
            return response;
        }
        exhausted.push((decision.model.clone(), decision.host));
        if exhausted.len() >= MAX_ATTEMPTS {
            return slot_exhausted_error(&decision.model, exhausted.len());
        }
        let mut snap = super::handlers::telemetry_snapshot(&router.telemetry);
        snap.wedged.extend(exhausted.iter().cloned());
        let Some(next) = router.scheduler.preview_admission(&policy, &snap) else {
            return slot_exhausted_error(&decision.model, exhausted.len());
        };
        let (host, backend) = if next.loaded {
            (next.host, next.backend)
        } else {
            let remaining = timeouts.request.saturating_sub(started.elapsed());
            match tokio::time::timeout(
                remaining,
                router.guard_placement(&cfg, &next.model, Some(&next.host), policy.required_host.as_deref()),
            )
            .await
            {
                Ok(Ok(approval)) => (
                    approval.host.unwrap_or(next.host),
                    approval.backend.unwrap_or(next.backend),
                ),
                Ok(Err(refusal)) => return refusal,
                Err(_) => {
                    return timeout_response(
                        "upstream_request_timeout",
                        "retry preflight timed out",
                    )
                }
            }
        };
        let Some(approved) = router.scheduler.reserve_approved(
            &policy,
            &snap,
            Some(&host),
            Some(&backend),
            decision.queued_ms,
        ) else {
            return slot_exhausted_error(&decision.model, exhausted.len());
        };
        reservation = approved;
    }
}

/// Unscheduled passthrough cannot safely choose a different deployment.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward_upstream(
    upstream_path: &str,
    req_headers: &HeaderMap,
    body: &Value,
    router: &RouterService,
    extra_headers: Option<&[(&str, &str)]>,
    tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    lease: Option<LeaseGuard>,
) -> Response {
    send_attempt(
        router,
        upstream_path,
        req_headers,
        body,
        body["model"].as_str().unwrap_or(""),
        None,
        extra_headers,
        tracker,
        slot_watch,
        lease,
        forward_timeouts(router).await,
        Instant::now(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_attempt(
    router: &RouterService,
    path: &str,
    headers: &HeaderMap,
    body: &Value,
    model: &str,
    direct: Option<&LeaseDecision>,
    extra_headers: Option<&[(&str, &str)]>,
    tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    lease: Option<LeaseGuard>,
    timeouts: ForwardTimeouts,
    started: Instant,
) -> Response {
    let gateway = direct.map_or(router.litellm_url.as_str(), |d| d.gateway_url.as_str());
    if !crate::render::host_is_local(gateway) {
        if let Some(t) = tracker {
            t.finish(400);
        }
        return (StatusCode::BAD_REQUEST, "local gateway required").into_response();
    }
    let base = gateway.trim_end_matches('/');
    let suffix = if base.ends_with("/v1") {
        path.strip_prefix("/v1").unwrap_or(path)
    } else {
        path
    };
    let mut req = router.proxy_client.post(format!("{base}{suffix}"));
    if let Some(d) = direct {
        if !d.api_key.is_empty() {
            req = req.bearer_auth(&d.api_key);
        }
    } else {
        for h in [
            "authorization",
            "x-api-key",
            "anthropic-version",
            "anthropic-beta",
        ] {
            if let Some(val) = headers.get(h) {
                req = req.header(h, val);
            }
        }
    }
    if let Some(accept) = headers.get("accept") {
        req = req.header("accept", accept);
    }
    for (k, v) in extra_headers.unwrap_or_default() {
        req = req.header(*k, *v);
    }
    let remaining = timeouts.request.saturating_sub(started.elapsed());
    let sent = if remaining.is_zero() {
        None
    } else {
        tokio::time::timeout(remaining, req.json(body).send())
            .await
            .ok()
    };
    let Some(sent) = sent else {
        if let Some(l) = lease {
            router.scheduler.record_placement_stall(&l.placement_key());
        }
        if let Some(t) = tracker {
            t.finish(504);
        }
        let detail = "upstream did not answer within the overall request budget";
        router.log_forward_failure(model, "upstream_request_timeout", detail);
        return timeout_response("upstream_request_timeout", detail);
    };
    let fwd = ForwardCtx {
        requested_model: model,
        router,
        log_path: router.decision_log_path.clone(),
    };
    stream_upstream_response_timed(
        sent,
        extra_headers,
        tracker,
        slot_watch,
        Some(fwd),
        lease,
        timeouts,
        started,
    )
    .await
}

const MAX_ATTEMPTS: usize = 3;
const MAX_BUFFERED_BYTES: usize = 16 * 1024 * 1024;
const SLOT_EXHAUSTED_MARKER: &str = "max_parallel_requests slots";
const SLOT_EXHAUSTED_PEEK_LIMIT: usize = 64 * 1024;

/// Private signal emitted only for a complete, buffered slot rejection.
#[derive(Clone)]
struct Exhausted;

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
    if !is_sse && (fwd.is_some() || status == StatusCode::TOO_MANY_REQUESTS) {
        let mut buf = Vec::new();
        let mut parsed = None;
        let failure = loop {
            match read_chunk(&mut upstream, timeouts, started).await {
                Ok(Some(chunk)) => {
                    if buf.len().saturating_add(chunk.len()) > MAX_BUFFERED_BYTES {
                        break Some("upstream_body_too_large");
                    }
                    buf.extend_from_slice(&chunk);
                }
                Ok(None) => {
                    // Some servers close a short JSON response cleanly without
                    // declaring its length. It is still not a complete answer.
                    parsed = serde_json::from_slice::<Value>(&buf).ok();
                    let expects_json = upstream
                        .headers()
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|s| s.to_ascii_lowercase().contains("json"))
                        || buf.trim_ascii_start().starts_with(b"{");
                    if status.is_success() && expects_json && parsed.is_none() {
                        break Some("upstream_invalid_json");
                    }
                    break None;
                }
                Err(phase) => break Some(phase),
            }
        };
        if let Some(phase) = failure {
            let timeout = phase.ends_with("_timeout");
            if timeout {
                if let Some((sched, key)) = &lease_info {
                    sched.record_placement_stall(key);
                }
            }
            if let Some(t) = tracker {
                t.finish(if timeout { 504 } else { 502 });
            }
            let detail = "upstream did not return a complete response";
            if let Some(fwd) = &fwd {
                fwd.router
                    .log_forward_failure(fwd.requested_model, phase, detail);
            }
            if timeout {
                return timeout_response(phase, detail);
            }
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error":{"message":detail,"type":phase,"partial":!buf.is_empty()}})),
            )
                .into_response();
        }
        if status.is_success() {
            if let Some((sched, key)) = &lease_info {
                sched.record_placement_progress(key, 1);
            }
            if let (Some(t), Some(value)) = (tracker.as_mut(), parsed.as_ref()) {
                t.on_json_value(value);
            }
        }
        if let Some(t) = tracker {
            t.finish(status.as_u16());
        }
        if status == StatusCode::TOO_MANY_REQUESTS
            && buf.len() <= SLOT_EXHAUSTED_PEEK_LIMIT
            && buf
                .windows(SLOT_EXHAUSTED_MARKER.len())
                .any(|w| w.eq_ignore_ascii_case(SLOT_EXHAUSTED_MARKER.as_bytes()))
        {
            if let Some(watch) = slot_watch {
                watch
                    .telemetry
                    .record_slot_exhausted(&watch.model, &watch.node);
            }
            let mut response = slot_exhausted_error(fwd.map_or("", |f| f.requested_model), 1);
            response.extensions_mut().insert(Exhausted);
            return response;
        }
        let bytes = fwd
            .and_then(|f| rewrite_model_alias(parsed?, f.requested_model))
            .unwrap_or(buf);
        let len = bytes.len();
        let mut response =
            buffered_upstream_response(bytes, status, upstream.headers(), extra_headers);
        response
            .headers_mut()
            .insert("content-length", HeaderValue::from(len));
        return response;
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
    struct StreamState {
        upstream: reqwest::Response,
        tracker: Option<StreamTracker>,
        lease: Option<LeaseGuard>,
        model: Option<String>,
        log_path: Option<PathBuf>,
        carry: Vec<u8>,
        saw_progress: bool,
        terminated: bool,
    }
    let state = StreamState {
        upstream,
        tracker,
        lease,
        model: fwd.as_ref().map(|f| f.requested_model.to_owned()),
        log_path: fwd.map(|f| f.log_path),
        carry: Vec::new(),
        saw_progress: false,
        terminated: false,
    };
    let stream = futures_util::stream::unfold(state, move |mut s| async move {
        if s.terminated {
            return None;
        }
        let next = read_chunk(&mut s.upstream, timeouts, started).await;
        let mut failed = None;
        let mut output = None;
        match next {
            Ok(Some(bytes)) => {
                if let Some(t) = s.tracker.as_mut() {
                    t.on_chunk(&bytes);
                    if !s.saw_progress && status.is_success() && t.saw_output() {
                        s.saw_progress = true;
                        if let Some(lease) = &s.lease {
                            lease
                                .scheduler_arc()
                                .record_placement_progress(&lease.placement_key(), 1);
                        }
                    }
                    s.terminated = t.saw_done();
                }
                // Rewrite complete lines only. An alias can span transport chunks.
                output = Some(if let Some(model) = s.model.as_deref() {
                    s.carry.extend_from_slice(&bytes);
                    if s.carry.len() > MAX_BUFFERED_BYTES {
                        failed = Some("upstream_event_too_large");
                    }
                    let mut out = Vec::new();
                    let mut start = 0;
                    for (i, b) in s.carry.iter().enumerate() {
                        if *b == b'\n' {
                            out.extend_from_slice(&rewrite_sse_line(&s.carry[start..i], model));
                            out.push(b'\n');
                            start = i + 1;
                        }
                    }
                    s.carry.drain(..start);
                    Bytes::from(out)
                } else {
                    bytes
                });
            }
            Ok(None) => {
                s.terminated = true;
                if let Some(model) = s.model.as_deref().filter(|_| !s.carry.is_empty()) {
                    output = Some(Bytes::from(rewrite_sse_line(&s.carry, model)));
                }
            }
            Err(phase) => failed = Some(phase),
        }
        if s.terminated
            && is_sse
            && status.is_success()
            && s.tracker.as_mut().is_some_and(StreamTracker::interrupted)
        {
            failed = Some("upstream_incomplete");
        }
        if let Some(phase) = failed {
            let timeout = phase.ends_with("_timeout");
            if timeout && !s.saw_progress {
                if let Some(lease) = &s.lease {
                    lease
                        .scheduler_arc()
                        .record_placement_stall(&lease.placement_key());
                }
            }
            if let Some(t) = s.tracker.take() {
                t.finish(if timeout { 504 } else { 502 });
            }
            if let Some(path) = &s.log_path {
                record_forward_failure(
                    path,
                    s.model.as_deref().unwrap_or(""),
                    phase,
                    "upstream stream interrupted",
                );
            }
            s.terminated = true;
            s.lease = None;
            let tail = if timeout {
                timeout_event(phase, s.model.as_deref(), is_sse)
            } else {
                Err(std::io::Error::other(phase))
            };
            return Some((tail, s));
        }
        if s.terminated {
            if let Some(t) = s.tracker.take() {
                t.finish(status.as_u16());
            }
            s.lease = None;
        }
        output.map(|bytes| (Ok(bytes), s))
    });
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
    //! backpressure through a fresh lease on a policy-compatible placement.
    //! Other rate limits pass through without a retry.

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

    async fn route_fixture(
        direct: bool,
        app: Router,
        allowed: &[&str],
        vision: bool,
    ) -> (Arc<RouterService>, Response) {
        let url = serve(app).await;
        let mut b = placement("hostB", &url);
        b["model_id"] = json!("m-native-b");
        b["supports_vision"] = json!(false);
        let mut router = RouterService::new(
            json!({
                "model_hosts": {"m": ["hostA", "hostB"]},
                "direct_local_proxy":direct,
                "placements":[placement("hostA", &url), b],
                "pools":{"test":{"models":["m"],"hosts":{"m":allowed},"thinking_budget":128}},
                "upstream_idle_timeout_ms":90,
                "upstream_request_timeout_ms":300
            }),
            &url,
            0,
        );
        router.telemetry = Arc::new(TelemetryStore::with_stats_path(None));
        let router = Arc::new(router);
        router.scheduler.update_cluster_state(&json!({"backends":{
            "hostA/llama_cpp":{"host":"hostA","backend":"llama_cpp","models":[{"id":"m"}]},
            "hostB/llama_cpp":{"host":"hostB","backend":"llama_cpp","models":[{"id":"m"}]}
        }}));
        let content = if vision {
            json!([{"type":"image_url"}])
        } else {
            json!("hello")
        };
        let resp = super::super::handlers::handle_model_request(
            super::super::handlers::AppState {
                router: router.clone(),
                site_path: None,
            },
            HeaderMap::new(),
            json!({"model":"pool/test","messages":[{"role":"user","content":content}]}),
            "/v1/chat/completions",
            "hello".into(),
        )
        .await;
        (router, resp)
    }

    #[tokio::test]
    async fn reliability_both_transports_obey_route_and_track_actual_attempt() {
        for direct in [true, false] {
            for (hosts, vision, can_retry) in [
                (vec!["hostA"], false, false),
                (vec!["hostA", "hostB"], true, false),
                (vec!["hostA", "hostB"], false, true),
            ] {
                let hits = Arc::new(AtomicUsize::new(0));
                let count = hits.clone();
                let app = Router::new().route(
                    "/v1/chat/completions",
                    post(move |headers: HeaderMap, Json(body): Json<Value>| {
                        count.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if headers["x-cuttle-host"] == "hostA" {
                                return slot_exhausted();
                            }
                            assert_eq!(body["reasoning_budget"], 128);
                            if direct {
                                assert_eq!(body["model"], "m-native-b");
                            } else {
                                assert_eq!(body["model"], "m@hostB");
                                assert_eq!(body["metadata"]["cuttle_host"], "hostB");
                            }
                            Json(json!({"model":"m","usage":{"completion_tokens":13}}))
                                .into_response()
                        }
                    }),
                );
                let (router, response) = route_fixture(direct, app, &hosts, vision).await;
                assert_eq!(
                    router.scheduler.capacity_snapshot(&Default::default())["active_leases"],
                    0
                );
                if can_retry {
                    assert_eq!(response.status(), StatusCode::OK);
                    assert_eq!(response.headers()["x-cuttle-host"], "hostB");
                    let snap = router.telemetry.snapshot();
                    assert_eq!(snap["total_tokens_served"], 13);
                    let recent = snap["recent_requests"].as_array().unwrap();
                    assert_eq!(recent.len(), 2);
                    assert_ne!(recent[0]["lease_id"], recent[1]["lease_id"]);
                    assert_eq!(recent[0]["backend"], "llama_cpp");
                    assert!(recent
                        .iter()
                        .any(|v| v["node"] == "hostB" && v["status"] == 200));
                    assert!(recent
                        .iter()
                        .any(|v| v["node"] == "hostA" && v["status"] == 429));
                    assert_eq!(hits.load(Ordering::SeqCst), 2);
                } else {
                    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert_eq!(hits.load(Ordering::SeqCst), 1);
                }
            }
        }
    }

    #[tokio::test]
    async fn reliability_buffered_usage_read_failure_and_idle_timeout() {
        for direct in [true, false] {
            for status in [200, 502, 504] {
                let app = Router::new().route(
                    "/v1/chat/completions",
                    post(move || async move {
                        let stream = futures_util::stream::once(async move {
                            if status == 504 {
                                tokio::time::sleep(Duration::from_millis(550)).await;
                            }
                            Ok::<_, std::io::Error>(Bytes::from_static(
                                br#"{"usage":{"completion_tokens":13}}"#,
                            ))
                        });
                        let mut response = Response::new(Body::from_stream(stream));
                        if status == 502 {
                            response
                                .headers_mut()
                                .insert("content-length", HeaderValue::from_static("2000"));
                        } else if status == 504 {
                            *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
                        }
                        response
                    }),
                );
                let (router, response) = route_fixture(direct, app, &["hostA"], false).await;
                assert_eq!(response.status(), status);
                let snap = router.telemetry.snapshot();
                assert_eq!(
                    snap["total_tokens_served"],
                    if status == 200 { 13 } else { 0 }
                );
                assert_eq!(snap["recent_requests"][0]["status"], status);
                assert_eq!(snap["recent_requests"].as_array().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn detects_images_in_responses_inputs() {
        assert!(request_has_vision(
            &json!({"input":[{"type":"input_image"}]})
        ));
        assert!(request_has_vision(
            &json!({"input":[{"content":[{"type":"input_image"}]}]})
        ));
        assert!(!request_has_vision(&json!({"input":"text"})));
    }

    #[tokio::test]
    async fn reliability_keepalive_does_not_mask_stalled_inference() {
        for direct in [true, false] {
            let app = Router::new().route(
                "/v1/chat/completions",
                post(|| async {
                    let keepalive = futures_util::stream::once(async {
                        Ok::<_, std::io::Error>(Bytes::from_static(
                            b": keepalive\n\ndata: {\"type\":\"ping\"}\n\n",
                        ))
                    });
                    (
                        [("content-type", "text/event-stream")],
                        Body::from_stream(keepalive.chain(futures_util::stream::pending())),
                    )
                }),
            );
            let (router, response) = route_fixture(direct, app, &["hostA"], false).await;
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("upstream_idle_timeout"));
            assert_eq!(router.scheduler.breaker_snapshot()[0]["host"], "hostA");
            assert_eq!(
                router.telemetry.snapshot()["recent_requests"][0]["status"],
                504
            );
        }
    }

    #[tokio::test]
    async fn reliability_retry_uses_original_deadline() {
        for direct in [true, false] {
            let app = Router::new().route(
                "/v1/chat/completions",
                post(|headers: HeaderMap| async move {
                    tokio::time::sleep(Duration::from_millis(190)).await;
                    if headers["x-cuttle-host"] == "hostA" {
                        slot_exhausted()
                    } else {
                        Json(json!({"model":"m"})).into_response()
                    }
                }),
            );
            let (router, response) = route_fixture(direct, app, &["hostA", "hostB"], false).await;
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
            let recent = &router.telemetry.snapshot()["recent_requests"];
            assert_eq!(recent[0]["node"], "hostB");
            assert_eq!(recent[1]["node"], "hostA");
            assert_eq!(
                router.scheduler.capacity_snapshot(&Default::default())["active_leases"],
                0
            );
        }
    }

    #[tokio::test]
    async fn reliability_done_releases_stream_without_waiting_for_transport_close() {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                let done = futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from_static(b"data: [DONE]\n\n"))
                });
                (
                    [("content-type", "text/event-stream")],
                    Body::from_stream(done.chain(futures_util::stream::pending())),
                )
            }),
        );
        let (router, response) = route_fixture(true, app, &["hostA"], false).await;
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(bytes, "data: [DONE]\n\n");
        assert_eq!(
            router.telemetry.snapshot()["recent_requests"][0]["status"],
            200
        );
        assert_eq!(
            router.scheduler.capacity_snapshot(&Default::default())["active_leases"],
            0
        );
    }

    #[tokio::test]
    async fn reliability_partial_stream_is_never_replayed() {
        for direct in [true, false] {
            for disconnect in [false, true] {
                let hits = Arc::new(AtomicUsize::new(0));
                let count = hits.clone();
                let app =
                    Router::new().route(
                        "/v1/chat/completions",
                        post(move || {
                            count.fetch_add(1, Ordering::SeqCst);
                            async {
                                ([("content-type","text/event-stream")],
                                "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n")
                            }
                        }),
                    );
                let (router, response) =
                    route_fixture(direct, app, &["hostA", "hostB"], false).await;
                assert_eq!(
                    router.scheduler.capacity_snapshot(&Default::default())["active_leases"],
                    1
                );
                if disconnect {
                    drop(response);
                } else {
                    assert!(axum::body::to_bytes(response.into_body(), 4096)
                        .await
                        .is_err());
                }
                assert_eq!(hits.load(Ordering::SeqCst), 1);
                assert_eq!(
                    router.telemetry.snapshot()["recent_requests"][0]["status"],
                    if disconnect { 499 } else { 502 }
                );
                assert_eq!(
                    router.scheduler.capacity_snapshot(&Default::default())["active_leases"],
                    0
                );
            }
        }
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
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
        assert_eq!(n, 1);
    }
}
