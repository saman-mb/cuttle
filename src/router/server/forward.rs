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
use std::sync::Arc;

use super::RouterService;
use crate::router::scheduler::LeaseGuard;
use crate::router::telemetry::{StreamTracker, TelemetryStore};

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
    };
    stream_upstream_response(
        req.json(body).send().await,
        extra_headers,
        tracker,
        slot_watch,
        Some(fwd),
        lease,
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
    };
    stream_upstream_response(
        req.json(body).send().await,
        extra_headers,
        tracker,
        slot_watch,
        Some(fwd),
        lease,
    )
    .await
}

const SLOT_EXHAUSTED_MARKER: &str = "max_parallel_requests slots";
const SLOT_EXHAUSTED_PEEK_LIMIT: usize = 64 * 1024;

pub(crate) async fn stream_upstream_response(
    upstream_res: Result<reqwest::Response, reqwest::Error>,
    extra_headers: Option<&[(&str, &str)]>,
    mut tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    fwd: Option<ForwardCtx<'_>>,
    lease: Option<LeaseGuard>,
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
        while let Some(chunk) = upstream.chunk().await.unwrap_or(None) {
            buf.extend_from_slice(&chunk);
            if buf.len() > SLOT_EXHAUSTED_PEEK_LIMIT {
                capped = true;
                break;
            }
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
            while let Some(chunk) = upstream.chunk().await.unwrap_or(None) {
                buf.extend_from_slice(&chunk);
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
    let stream = futures_util::stream::unfold(
        (
            upstream.bytes_stream(),
            tracker,
            status_u16,
            Vec::new(),
            requested_model,
            lease,
        ),
        |(mut inner, mut trk, st, mut carry, model, lease)| async move {
            match inner.next().await {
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
                    Some((Ok::<_, std::io::Error>(out), (inner, trk, st, carry, model, lease)))
                }
                Some(Err(e)) => {
                    if let Some(t) = trk.take() {
                        t.finish(StatusCode::BAD_GATEWAY.as_u16());
                    }
                    Some((Err(std::io::Error::other(e)), (inner, None, st, carry, model, lease)))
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
                        return Some((Ok::<_, std::io::Error>(Bytes::from(line)), (inner, trk, st, carry, model, lease)));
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
