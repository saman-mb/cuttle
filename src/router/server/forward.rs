//! Upstream forwarding (issue #33 / #39 / #89): litellm proxying, SSE and
//! buffered streaming, model-alias canonicalization, cuttle metadata
//! injection, and slot-exhaustion detection. Split out of `server.rs`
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
use crate::router::scheduler::LeaseGuard;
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
    tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    lease: Option<LeaseGuard>,
) -> Response {
    if !crate::render::host_is_local(gateway_url) {
        return (StatusCode::BAD_REQUEST, "local engine required").into_response();
    }
    let base = gateway_url.trim_end_matches('/');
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
    if !api_key.is_empty() {
        req = req.header("Authorization", format!("Bearer {api_key}"));
    }
    if let Some(accept) = req_headers.get("accept").and_then(|v| v.to_str().ok()) {
        req = req.header("accept", accept);
    }
    if let Some(extras) = extra_headers {
        for (k, v) in extras {
            req = req.header(*k, *v);
        }
    }
    let fwd = ForwardCtx {
        requested_model: canonical_model,
        router,
        log_path: router.decision_log_path.clone(),
    };
    // Issue #126: the overall request budget starts before the send so a
    // wedged connect/header wait cannot outlive it either; the lease drops
    // when this function returns on the timeout path.
    let timeouts = forward_timeouts(router).await;
    let started = Instant::now();
    let upstream_res =
        match tokio::time::timeout(timeouts.request, req.json(body).send()).await {
            Ok(res) => res,
            Err(_) => {
                if let Some(t) = tracker {
                    t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
                }
                record_forward_failure(
                    &fwd.log_path,
                    fwd.requested_model,
                    "upstream_request_timeout",
                    "upstream did not answer within the overall request budget",
                );
                return timeout_response(
                    "upstream_request_timeout",
                    "upstream did not answer within the overall request budget",
                );
            }
        };
    stream_upstream_response_timed(
        upstream_res,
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
    if !crate::render::host_is_local(&router.litellm_url) {
        return (StatusCode::BAD_REQUEST, "local gateway required").into_response();
    }
    let url = format!("{}{}", router.litellm_url, upstream_path);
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
    // Issue #33/#39: carry the client's requested model name (the body's
    // value, which may hold a `@host` pin) for alias canonicalization, and
    // the router for `forward_failed` records when the send fails.
    let requested_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let fwd = ForwardCtx {
        requested_model: &requested_model,
        router,
        log_path: router.decision_log_path.clone(),
    };
    // Issue #126: bound the whole forward — send, headers, and every
    // streamed chunk — so a stalled upstream cannot pin the placement lease
    // until TCP death. On timeout the lease drops with this frame.
    let timeouts = forward_timeouts(router).await;
    let started = Instant::now();
    let upstream_res =
        match tokio::time::timeout(timeouts.request, req.json(body).send()).await {
            Ok(res) => res,
            Err(_) => {
                if let Some(t) = tracker {
                    t.finish(StatusCode::GATEWAY_TIMEOUT.as_u16());
                }
                record_forward_failure(
                    &fwd.log_path,
                    fwd.requested_model,
                    "upstream_request_timeout",
                    "upstream did not answer within the overall request budget",
                );
                return timeout_response(
                    "upstream_request_timeout",
                    "upstream did not answer within the overall request budget",
                );
            }
        };
    stream_upstream_response_timed(
        upstream_res,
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

const SLOT_EXHAUSTED_MARKER: &str = "max_parallel_requests slots";
const SLOT_EXHAUSTED_PEEK_LIMIT: usize = 64 * 1024;

/// Legacy entry point (router-internal passthrough): forward with the
/// default issue #126 budget.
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
    // Issue #89: litellm signals a wedged deployment with 429 plus a
    // slot-exhaustion error body. Buffer that small JSON error, record the
    // event, and pass the body through unchanged; other responses stream
    // through as before.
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
        }
        let mut resp = Response::new(Body::from(buf));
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
        return resp;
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
                return Some((tail, (inner, trk, st, carry, model, None, timeouts, started, log_path, is_sse, true)));
            }
            let wait = timeouts.idle.min(remaining);
            let next = match tokio::time::timeout(wait, inner.next()).await {
                Ok(item) => item,
                Err(_) => {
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
                    return Some((tail, (inner, trk, st, carry, model, None, timeouts, started, log_path, is_sse, true)));
                }
            };
            match next {
                Some(Ok(bytes)) => {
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
                    Some((Ok::<_, std::io::Error>(out), (inner, trk, st, carry, model, lease, timeouts, started, log_path, is_sse, terminated)))
                }
                Some(Err(e)) => {
                    if let Some(t) = trk.take() {
                        t.finish(StatusCode::BAD_GATEWAY.as_u16());
                    }
                    Some((Err(std::io::Error::other(e)), (inner, None, st, carry, model, lease, timeouts, started, log_path, is_sse, terminated)))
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
                        return Some((Ok::<_, std::io::Error>(Bytes::from(line)), (inner, trk, st, carry, model, lease, timeouts, started, log_path, is_sse, terminated)));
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
