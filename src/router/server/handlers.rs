//! HTTP handlers and app wiring: route/healthz/telemetry/schedule/reload
//! endpoints, the model-request forward path, passthrough proxying, and
//! `create_app`/`run_router`. Split out of `server.rs` (issue #63); pure
//! move, behavior unchanged.

use anyhow::Result;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{body::Body, Json, Router as AxumRouter};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;

use super::classify::{classify_prompt, conversation_need_tokens, estimate_tokens, message_text};
use super::forward::{
    apply_pool_thinking_controls, forward_direct_local, forward_upstream, inject_cuttle_metadata,
    request_has_tools, request_has_vision, stream_upstream_response, SlotWatch,
};
use super::sticky::{affinity_session_key, resolve_sticky_path, ClassifyHit};
use super::{EnsureOutcome, RouterService};
use crate::daemon::shutdown_signal;
use crate::router::config::routing_config;
use crate::router::scheduler::{AcquireError, Priority, ScheduleRequest, TelemetrySnapshot};
use crate::router::telemetry::TelemetryStore;
use crate::schema::load_and_validate;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) router: Arc<RouterService>,
    pub(crate) site_path: Option<PathBuf>,
}

async fn handle_route(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let tier_hdr = {
        let header_name = st.router.config.read().await.tier_header.clone();
        headers
            .get(header_name.as_str())
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    if let Some(objective) = body["swarm_context"].as_str() {
        let tier = st.router.swarm_tier(objective, "trivial").await;
        return (StatusCode::OK, Json(json!({"worker_mode":crate::modes::profile_for_tier(tier)})));
    }
    let res = st.router.route_payload(&body, tier_hdr.as_deref()).await;
    (StatusCode::OK, Json(res))
}

async fn handle_healthz(State(st): State<AppState>) -> impl IntoResponse {
    (StatusCode::OK, Json(st.router.health().await))
}

async fn handle_telemetry(State(st): State<AppState>) -> impl IntoResponse {
    let mut snap = st.router.telemetry.snapshot();
    snap["circuit_breakers"] = Value::Array(st.router.scheduler.breaker_snapshot());
    (StatusCode::OK, Json(snap))
}

async fn handle_schedule(State(st): State<AppState>) -> impl IntoResponse {
    let measured = st.router.telemetry.measured_tps_map();
    let wedged = st.router.telemetry.wedged_set();
    (
        StatusCode::OK,
        Json(st.router.scheduler.debug_snapshot(&measured, &wedged)),
    )
}

pub(super) fn telemetry_snapshot(t: &TelemetryStore) -> TelemetrySnapshot {
    TelemetrySnapshot {
        measured_tps: t.measured_tps_map(),
        measured_tps_by_k: t.measured_tps_by_concurrency(),
        measured_prefill_tps: t.measured_prefill_tps(),
        avg_out_tokens: t.avg_output_tokens(),
        wedged: t.wedged_set(),
        observed_duty_cycle: t.observed_duty_cycle(),
    }
}

async fn handle_capacity(State(st): State<AppState>) -> impl IntoResponse {
    let snap = telemetry_snapshot(&st.router.telemetry);
    let mut capacity = st.router.scheduler.capacity_snapshot(&snap);
    capacity["active_mode"] = json!(st.router.config.read().await.active_mode);
    (StatusCode::OK, Json(capacity))
}

async fn handle_pool_warm(
    State(st): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> impl IntoResponse {
    let targets = st.router.scheduler.warm_candidates_for_pool(&name);
    if targets.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": format!("pool '{name}' has no eligible placements") })),
        );
    }
    let cfg = st.router.config.read().await.clone();
    let mut futs = Vec::new();
    for (model, host) in targets {
        let router = Arc::clone(&st.router);
        let cfg_c = cfg.clone();
        futs.push(tokio::spawn(async move {
            let res = router.guard_explicit(&cfg_c, &model, Some(&host)).await;
            json!({
                "model": model,
                "host": host,
                "ok": res.is_ok(),
            })
        }));
    }
    let mut results = Vec::new();
    for f in futs {
        if let Ok(v) = f.await {
            results.push(v);
        }
    }
    (StatusCode::OK, Json(json!({ "ok": true, "pool": name, "warmed": results })))
}

async fn handle_reload(State(st): State<AppState>) -> impl IntoResponse {
    let Some(site_path) = &st.site_path else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "router started without --site" })),
        );
    };
    let site = match load_and_validate(site_path) {
        Ok(s) => s,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": e.0 }))),
    };
    st.router.apply_config(routing_config(&site)).await;
    let tiers = st.router.config.read().await.tier_order.clone();
    (StatusCode::OK, Json(json!({ "ok": true, "tiers": tiers, "active_mode": st.router.config.read().await.active_mode })))
}

pub fn extract_responses_prompt(body: &Value) -> String {
    match body.get("input") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            for item in items.iter().rev() {
                if let Some(s) = item.as_str() {
                    return s.to_string();
                }
                if item.get("role").and_then(|v| v.as_str()) == Some("user") {
                    match item.get("content") {
                        Some(Value::String(s)) => return s.clone(),
                        Some(Value::Array(arr)) => {
                            let parts: Vec<&str> = arr
                                .iter()
                                .filter(|b| {
                                    matches!(
                                        b.get("type").and_then(|v| v.as_str()),
                                        Some("text" | "input_text")
                                    )
                                })
                                .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
                                .collect();
                            return parts.join(" ");
                        }
                        _ => {}
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn take_worker_tag(body: &mut Value) -> Option<String> {
    let tag = body.get_mut("metadata")?.as_object_mut()?.remove("cuttle_worker")?;
    let id = tag.as_str()?;
    let valid = id.len() == 36 && id.bytes().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() }
    });
    valid.then(|| id.to_owned())
}

#[test]
fn worker_tag_is_transient_and_rejects_free_text() {
    for (tag, valid) in [("not a worker", false), ("d1bea9af-e130-4310-84a3-4bb2cea15360", true)] {
        let mut body = json!({"metadata":{"cuttle_worker":tag,"keep":true}});
        assert_eq!(take_worker_tag(&mut body).is_some(), valid);
        assert_eq!(body, json!({"metadata":{"keep":true}}));
    }
}

pub(crate) async fn handle_model_request(
    st: AppState,
    headers: HeaderMap,
    mut body: Value,
    upstream_path: &str,
    prompt: String,
) -> Response {
    st.router.counters.lock().unwrap().requests_total += 1;
    if provider_override(&body) {
        return (StatusCode::BAD_REQUEST,Json(json!({"error":"request must use a configured model"}))).into_response();
    }
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Issue #79: the context guard measures the whole conversation payload
    // (the same sum `/route` reports) — not the bounded classification
    // transcript (capped, would under-count) and not just the last user turn
    // (a 200k-token transcript ending in "ok" is still a 200k-token request).
    let empty_msgs: Vec<Value> = Vec::new();
    // Volatile display-only correlation. Never forward the worker ID to inference.
    let worker = take_worker_tag(&mut body);
    let swarm_context = body.as_object_mut().and_then(|o| o.remove("swarm_context"));
    let body_msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_msgs);
    let need_tokens = if body_msgs.is_empty() {
        estimate_tokens(&prompt)
    } else {
        conversation_need_tokens(body_msgs)
    };

    let pool_header = headers
        .get("x-cuttle-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let mut pool_name = model
        .strip_prefix("pool/")
        .map(ToString::to_string)
        .or(pool_header);
    if let Some(worker @ ("local-worker" | "local-worker-speed" | "local-worker-intelligence")) = pool_name.as_deref() {
        let tools = body["tools"].as_array().is_some_and(|v| !v.is_empty());
        let user = super::classify::extract_last_user(body_msgs);
        let floor = crate::modes::worker_floor(if user.is_empty() { &prompt } else { &user }, tools);
        let mode = st.router.config.read().await.active_mode.clone();
        if mode == "auto" {
            // A resolved pool pins the whole swarm. Unqualified clients may supply
            // a shared objective, otherwise use their first user turn.
            let objective = swarm_context.as_ref().and_then(Value::as_str).filter(|v| !v.trim().is_empty())
                .or_else(|| body_msgs.iter().find(|v| v["role"] == "user").and_then(|v| v["content"].as_str()))
                .unwrap_or(&prompt);
            let mut classified = None;
            let profile = if let Some(profile) = worker.strip_prefix("local-worker-") {
                profile
            } else {
                let tier = st.router.swarm_tier(objective, "trivial").await;
                let profile = crate::modes::profile_for_tier(tier);
                if objective == prompt {
                    classified = Some(crate::modes::reviewed_tier(tier, None, floor));
                }
                profile
            };
            let tier = match classified {
                Some(tier) => tier,
                None => st.router.swarm_tier(&prompt, floor).await,
            };
            let role = crate::modes::worker_pool(profile, tier);
            pool_name = Some(format!("{role}-{profile}"));
        } else if worker == "local-worker" && !mode.is_empty() {
            let tier = st.router.swarm_tier(&prompt, floor).await;
            pool_name = Some(crate::modes::worker_pool(&mode, tier).to_string());
        }
    }
    // Check explicit models before scheduling so a long prompt isn't retried as an outage.
    if pool_name.is_none() && model != "auto" {
        let cfg = st.router.config.read().await;
        if let Some(context) = cfg.contexts.get(&model) {
            if need_tokens > *context {
                let fits = st.router.models_that_fit(&cfg, need_tokens);
                let advice = if fits.is_empty() {
                    "no configured model can hold this prompt; raise a model's context or shorten it"
                        .to_string()
                } else {
                    format!("use {}", fits.join(", "))
                };
                // Issue #39: pre-forward guard refusal — record before answering.
                st.router.log_forward_failure(
                    &model,
                    "guard_refusal",
                    &format!("prompt is ~{need_tokens} tokens but {model} has a {context}-token context window"),
                );
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": format!(
                                "prompt is ~{need_tokens} tokens but {model} has a {context}-token context window; {advice}"
                            ),
                            "type": "context_length_error",
                            "model": model,
                            "needed_tokens": need_tokens,
                            "context_window": context,
                        }
                    })),
                )
                    .into_response();
            }
        }
    }
    let is_explicit_local_scheduled = pool_name.is_none()
        && model != "auto"
        && st.router.scheduler.has_placements_for(&model);

    if pool_name.is_some() || is_explicit_local_scheduled {
        let is_pool = pool_name.is_some();
        let pool = pool_name.unwrap_or_default();
        if is_pool {
            st.router.counters.lock().unwrap().pool_routed += 1;
        } else {
            st.router.counters.lock().unwrap().passthrough += 1;
        }
        let exclude_families: Vec<String> = headers
            .get("x-cuttle-exclude-family")
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let aff_key = affinity_session_key(&headers, body_msgs);
        let priority = Priority::from_header(
            headers
                .get("x-cuttle-priority")
                .and_then(|v| v.to_str().ok()),
        );
        let requires_vision = request_has_vision(&body);
        let has_tools = request_has_tools(&body, body_msgs);
        let snap = telemetry_snapshot(&st.router.telemetry);
        let mut sched_req = ScheduleRequest {
            pool: pool.clone(),
            explicit_model: (!is_pool).then(|| model.clone()),
            session_key: aff_key.clone(),
            need_tokens,
            exclude_families,
            requires_vision,
            has_tools,
            priority,
        };
        let queue_timeout =
            Duration::from_millis(st.router.config.read().await.queue_timeout_ms.max(1000));
        // Issue #137: run the preflight/memory guard BEFORE lease admission.
        // A preview picks the placement this request would get without
        // touching a slot, so a guard refusal answers with zero
        // acquire/release churn instead of pinning capacity it will not use.
        // The preview uses the same scoring as acquisition; a placement that
        // flips loaded/unloaded between preview and acquire (a /state refresh
        // landing in between) is skipped as loaded, matching the guard's
        // own "loaded placements need no /ensure" rule.
        let preview = st.router.scheduler.preview_admission(&sched_req, &snap);
        let mut guard_approved: Option<EnsureOutcome> = None;
        if let Some(pv) = preview.as_ref().filter(|pv| !pv.loaded) {
            let cfg = st.router.config.read().await.clone();
            match st
                .router
                .guard_explicit(&cfg, &pv.model, Some(&pv.host))
                .await
            {
                Ok(approved) => guard_approved = Some(approved),
                Err(refusal) => return refusal,
            }
        }
        let (mut decision, mut lease_guard) = match st
            .router
            .scheduler
            .acquire_lease_queued(&sched_req, &snap, queue_timeout)
            .await
        {
            Ok(res) => res,
            Err(AcquireError::QueueTimeout) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("retry-after", "2")],
                    Json(json!({
                        "error": {
                            "message": format!("queue timeout waiting for slot in '{model}'"),
                            "type": "queue_timeout",
                        }
                    })),
                )
                    .into_response();
            }
            Err(AcquireError::NoEligiblePlacement) => {
                st.router.log_forward_failure(
                    &model,
                    "pool_unavailable",
                    &format!("no eligible placement for '{model}' (~{need_tokens} tokens)"),
                );
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "error": {
                            "message": format!("no eligible placement for '{model}'"),
                            "type": "pool_unavailable",
                            "pool": pool,
                        }
                    })),
                )
                    .into_response();
            }
        };
        // The guard already ran before the lease (issue #137); when it
        // approved a different engine than the lease landed on, re-reserve
        // exactly the approved placement.
        if let Some(approved) = guard_approved {
            let host = approved.host.as_deref().unwrap_or(&decision.host);
            let backend = approved.backend.as_deref();
            if host != decision.host || backend.is_some_and(|b| b != decision.backend) {
                // preferred_host is a hint. Never send a request to the
                // original engine after /ensure selected a different one.
                drop(lease_guard);
                sched_req.explicit_model = Some(decision.model.clone());
                let Some(updated) = st.router.scheduler.reserve_approved(
                    &sched_req,
                    &snap,
                    Some(host),
                    backend,
                    decision.queued_ms,
                ) else {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": {
                            "type": "placement_unavailable",
                            "message": format!("Worker {host} cannot serve {} right now. Retry when capacity is available.", decision.model)
                        }})),
                    )
                        .into_response();
                };
                (decision, lease_guard) = updated;
            }
        }

        let cfg_direct = st.router.config.read().await.direct_local_proxy;
        let can_direct = cfg_direct
            && !decision.gateway_url.is_empty()
            && matches!(upstream_path, "/v1/chat/completions" | "/v1/responses");

        let watch = SlotWatch {
            model: decision.model.clone(),
            node: decision.host.clone(),
            telemetry: Arc::clone(&st.router.telemetry),
        };
        let mut tracker_inner = st.router.telemetry.begin_worker_stream(
            decision.model.clone(),
            decision.host.clone(),
            None,
            worker,
        );
        tracker_inner.set_session_key(aff_key.clone());
        let tracker = Some(tracker_inner);
        let etc_str = decision.etc_ms.to_string();
        let queued_str = decision.queued_ms.to_string();
        let mut resp_headers: Vec<(&str, &str)> = vec![
            ("x-served-model", decision.model.as_str()),
            ("x-cuttle-host", decision.host.as_str()),
            ("x-cuttle-backend", decision.backend.as_str()),
            ("x-cuttle-etc-ms", etc_str.as_str()),
            ("x-cuttle-queued-ms", queued_str.as_str()),
        ];
        if !decision.pool.is_empty() {
            resp_headers.push(("x-cuttle-pool", decision.pool.as_str()));
        }
        if let Some(mf) = decision.migrated_from.as_deref() {
            resp_headers.push(("x-cuttle-migrated-from", mf));
        }

        let resp = if can_direct {
            st.router.counters.lock().unwrap().direct_local += 1;
            resp_headers.push(("x-cuttle-direct", "true"));
            if let Some(obj) = body.as_object_mut() {
                obj.insert("model".into(), json!(decision.model_id));
            }
            apply_pool_thinking_controls(
                &mut body,
                &decision.backend,
                decision.thinking_budget,
                decision.reasoning_effort.as_deref(),
            );
            forward_direct_local(
                &decision.gateway_url,
                &decision.api_key,
                upstream_path,
                &headers,
                &body,
                &decision.model,
                &st.router,
                Some(&resp_headers),
                tracker,
                Some(&watch),
                Some(lease_guard),
            )
            .await
        } else {
            let forwarded = {
                let cfg = st.router.config.read().await;
                RouterService::pinned_name(&cfg, &decision.model, Some(&decision.host))
            };
            if let Some(obj) = body.as_object_mut() {
                obj.insert("model".into(), json!(forwarded));
            }
            inject_cuttle_metadata(
                &mut body,
                upstream_path,
                &decision.host,
                Some(&decision.backend),
            );
            if upstream_path != "/v1/messages" && !decision.pool.is_empty() {
                if let Some(meta_obj) = body.get_mut("metadata").and_then(|v| v.as_object_mut()) {
                    meta_obj.insert("cuttle_pool".into(), json!(decision.pool));
                    meta_obj.insert("cuttle_model".into(), json!(decision.model));
                    meta_obj.insert("cuttle_etc_ms".into(), json!(decision.etc_ms));
                }
            }
            forward_upstream(
                upstream_path,
                &headers,
                &body,
                &st.router,
                Some(&resp_headers),
                tracker,
                Some(&watch),
                Some(lease_guard),
            )
            .await
        };
        return resp;
    }

    if model != "auto" {
        {
            let cfg = st.router.config.read().await;
            if !cfg.model_nodes.contains_key(&model) && !(cfg.model_nodes.is_empty() && cfg.tiers.values().flatten().any(|id| id==&model)) && !model.rsplit_once('@').is_some_and(|(id,host)| cfg.model_hosts.get(id).is_some_and(|hosts|hosts.iter().any(|h|h==host))) {return (StatusCode::NOT_FOUND,Json(json!({"error":"unknown local model"}))).into_response();}
        }
        let aff_key = affinity_session_key(&headers, body_msgs);
        let pref_host = aff_key
            .as_deref()
            .and_then(|k| st.router.preferred_host(k, &model));
        let model_lock = st.router.ensure_lock(&model);
        let ensure_guard = model_lock.lock().await;
        let (pinned, actual_host, actual_backend) = {
            // Clone and drop the config guard before awaiting the controller:
            // the guard may sleep through busy-retry budget (issue #16) and
            // must not hold the lock across that wait (issue #82).
            let cfg = st.router.config.read().await.clone();
            match st
                .router
                .guard_explicit(&cfg, &model, pref_host.as_deref())
                .await
            {
                Ok(outcome) => {
                    if let (Some(k), Some(h)) = (aff_key.as_deref(), outcome.host.as_deref()) {
                        st.router.remember_host(k, &model, h);
                    }
                    let pinned =
                        RouterService::pinned_name(&cfg, &model, outcome.host.as_deref());
                    ((pinned != model).then_some(pinned), outcome.host, outcome.backend)
                }
                Err(refusal) => {
                    st.router.counters.lock().unwrap().guard_refusals += 1;
                    // Issue #39: the controller /ensure guard refused; record
                    // before answering with the refusal.
                    st.router.log_forward_failure(
                        &model,
                        "guard_refusal",
                        "controller /ensure guard refused the request",
                    );
                    return refusal;
                }
            }
        };
        if let Some(pinned) = pinned {
            if let Some(obj) = body.as_object_mut() {
                obj.insert("model".into(), json!(pinned));
            }
        }
        st.router.counters.lock().unwrap().passthrough += 1;
        let node = match actual_host {
            Some(h) => h,
            None => st.router.config.read().await.node_for(&model),
        };
        let watch = SlotWatch {
            model: model.clone(),
            node: node.clone(),
            telemetry: Arc::clone(&st.router.telemetry),
        };
        let tracker = if model.is_empty() {
            None
        } else {
            Some(
                st.router
                    .telemetry
                    .begin_stream(model, node.clone(), None),
            )
        };
        drop(ensure_guard);
        let mut resp_headers: Vec<(&str, &str)> = Vec::new();
        if !node.is_empty() {
            resp_headers.push(("x-cuttle-host", node.as_str()));
        }
        if let Some(b) = actual_backend.as_deref().filter(|b| !b.is_empty()) {
            resp_headers.push(("x-cuttle-backend", b));
        }
        inject_cuttle_metadata(
            &mut body,
            upstream_path,
            &node,
            actual_backend.as_deref(),
        );
        let extra = (!resp_headers.is_empty()).then_some(resp_headers.as_slice());
        return forward_upstream(
            upstream_path,
            &headers,
            &body,
            &st.router,
            extra,
            tracker,
            Some(&watch),
            None,
        )
        .await;
    }

    st.router.counters.lock().unwrap().auto_routed += 1;
    // Issue #40: classify the conversation with sticky-tier reuse; the bounded
    // transcript is the fallback for prompt-only callers.
    let empty_msgs: Vec<Value> = Vec::new();
    let body_msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_msgs);
    let tier_header = st.router.config.read().await.tier_header.clone();
    let header_tier = headers
        .get(&tier_header)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let has_body_tools = body
        .get("tools")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    let hit = if body_msgs.is_empty() {
        match header_tier {
            Some(h) => st.router.classify_for_with_header(&[], Some(&h)).await,
            None => {
                let (tier, _conf) = st.router.classify(&prompt).await;
                ClassifyHit {
                    tier,
                    reason: "classified".to_string(),
                }
            }
        }
    } else {
        st.router
            .classify_for_request(body_msgs, has_body_tools, header_tier.as_deref())
            .await
    };
    let tier = hit.tier;
    let aff_key = affinity_session_key(&headers, body_msgs);
    let tier_lock = st.router.ensure_lock(&format!("tier:{tier}"));
    let ensure_guard = tier_lock.lock().await;
    let req = ScheduleRequest {
        session_key: aff_key,
        need_tokens,
        requires_vision: request_has_vision(&body),
        has_tools: request_has_tools(&body, body_msgs),
        ..Default::default()
    };
    let Some((resolved, host, lease)) = st
        .router
        .reserve_auto(&tier, req)
        .await
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "message": "no model available from auto-routing",
                    "type": "routing_error",
                }
            })),
        )
            .into_response();
    };
    let forwarded = {
        let cfg = st.router.config.read().await;
        RouterService::pinned_name(&cfg, &resolved, host.as_deref())
    };
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".into(), json!(forwarded));
    }
    st.router.log_decision_with_reason(
        &prompt,
        &tier,
        &resolved,
        "ensure",
        &[],
        Some(&hit.reason),
    );
    let node = match host {
        Some(h) => h,
        None => st.router.config.read().await.node_for(&resolved),
    };
    let watch = SlotWatch {
        model: resolved.clone(),
        node: node.clone(),
        telemetry: Arc::clone(&st.router.telemetry),
    };
    let tracker = Some(
        st.router
            .telemetry
            .begin_stream(resolved.clone(), node.clone(), Some(tier)),
    );
    drop(ensure_guard);
    let mut resp_headers: Vec<(&str, &str)> = vec![("x-served-model", &resolved)];
    if !node.is_empty() {
        resp_headers.push(("x-cuttle-host", node.as_str()));
    }
    inject_cuttle_metadata(&mut body, upstream_path, &node, None);
    forward_upstream(
        upstream_path,
        &headers,
        &body,
        &st.router,
        Some(resp_headers.as_slice()),
        tracker,
        Some(&watch),
        lease,
    )
    .await
}

async fn handle_chat_completions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let empty = Vec::new();
    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);
    let prompt = classify_prompt(msgs);
    handle_model_request(st, headers, body, "/v1/chat/completions", prompt).await
}

async fn handle_messages(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let empty = Vec::new();
    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);
    let prompt = classify_prompt(msgs);
    handle_model_request(st, headers, body, "/v1/messages", prompt).await
}

/// Issue #75: `POST /v1/messages/count_tokens` is pure local arithmetic.
/// It estimates input tokens with the same extraction the classifier uses
/// (`message_text` per message) plus the Anthropic top-level `system` field
/// and tool definitions, then answers `{"input_tokens": n}`. It never
/// resolves `model: auto`, never ensures/loads a model, and never forwards
/// upstream or to the cloud. The response carries `x-cuttle-estimate: true`
/// so consumers can tell the estimate from an engine tokenizer.
async fn handle_count_tokens(Json(body): Json<Value>) -> Response {
    let invalid = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": message},
            })),
        )
            .into_response()
    };
    let Some(msgs) = body.get("messages").and_then(|v| v.as_array()) else {
        return invalid("messages: field is required and must be an array");
    };
    if msgs.is_empty() {
        return invalid("messages: at least one message is required");
    }
    let mut parts: Vec<String> = Vec::new();
    // Anthropic carries `system` outside `messages`; message_text flattens
    // both the string and the text-block-array forms.
    if let Some(sys) = body.get("system") {
        let text = message_text(Some(sys));
        if !text.trim().is_empty() {
            parts.push(text);
        }
    }
    parts.extend(msgs.iter().map(|m| message_text(m.get("content"))));
    // Tool definitions count as prompt text: name, description, schema.
    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        for tool in tools {
            let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let desc = tool.get("description").and_then(|v| v.as_str()).unwrap_or("");
            let schema = tool
                .get("input_schema")
                .map(|s| s.to_string())
                .unwrap_or_default();
            parts.push(format!("{name} {desc} {schema}"));
        }
    }
    // `model` is deliberately ignored: any string, including "auto" or a
    // deployment alias, counts identically.
    let input_tokens = estimate_tokens(&parts.join("\n"));
    let mut resp = (StatusCode::OK, Json(json!({"input_tokens": input_tokens}))).into_response();
    resp.headers_mut().insert(
        HeaderName::from_static("x-cuttle-estimate"),
        HeaderValue::from_static("true"),
    );
    resp
}

async fn handle_responses(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let prompt = extract_responses_prompt(&body);
    handle_model_request(st, headers, body, "/v1/responses", prompt).await
}

async fn handle_passthrough(
    State(st): State<AppState>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !crate::render::host_is_local(&st.router.litellm_url) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match (&method,uri.path()) {
        (&Method::GET, "/v1/models" | "/models") => (),
        (&Method::POST, "/v1/embeddings" | "/v1/completions" | "/v1/rerank") => {
            let Ok(input)=serde_json::from_slice::<Value>(&body) else {return StatusCode::BAD_REQUEST.into_response()};
            if !input["model"].as_str().is_some_and(|id|st.router.scheduler.has_placements_for(id)) || provider_override(&input){
                return StatusCode::BAD_REQUEST.into_response();
            }
        }
        _=>return StatusCode::NOT_FOUND.into_response(),
    }
    let pq = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let url = format!("{}{}", st.router.litellm_url, pq);
    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .unwrap_or(reqwest::Method::GET);
    let mut req = st.router.proxy_client.request(req_method, &url);
    for h in [
        "authorization",
        "x-api-key",
        "anthropic-version",
        "anthropic-beta",
        "content-type",
        "accept",
    ] {
        if let Some(val) = headers.get(h) {
            req = req.header(h, val);
        }
    }
    if matches!(method, Method::POST | Method::PUT | Method::PATCH) && !body.is_empty() {
        req = req.body(body.to_vec());
    }
    // Known gap (issue #33): passthrough responses are not alias-rewritten;
    // only the model-routed forward path canonicalizes echoed `model` names.
    stream_upstream_response(req.send().await, None, None, None, None, None).await
}

/// Issue #105 data-plane proxy consumer: `/proxy/<host>/<backend>/<tail>`.
/// An enrolled agent's engines are loopback-bound on its own box, so the
/// coordinator dials `http://<worker>:<port>/proxy/<host>/<backend>/<tail>`
/// with the enrolled agent token; a host declared in the site's `hosts`
/// mapping resolves locally against that entry's backends. Closed set only —
/// anything else 404s, so the route is never an open relay.
async fn handle_coordinator_proxy(
    State(st): State<AppState>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown host/backend — the proxy only resolves enrolled agents and the site's declared hosts on the coordinator's own machine or local network" })),
        )
            .into_response()
    };
    let rest = uri.path().strip_prefix("/proxy/").unwrap_or("");
    let mut parts = rest.splitn(3, '/');
    let host = parts.next().unwrap_or("");
    let backend = parts.next().unwrap_or("");
    let tail = parts.next().unwrap_or("");
    if host.is_empty() || backend.is_empty() || tail.is_empty() {
        return not_found();
    }

    // (a) Enrolled agent: hop through its worker proxy with its token.
    let mut target = String::new();
    let mut agent_token: Option<String> = None;
    if let Some(agent) = crate::nodes::load_enrolled_agents().get(host) {
        let base = agent.agent_url.trim_end_matches('/');
        target = format!("{base}/proxy/{host}/{backend}/{tail}");
        agent_token = Some(agent.agent_token.clone());
    } else if let Some(site_path) = &st.site_path {
        // (b) Site-declared host: resolve only that host's own backends entry,
        // same closed-set rule the worker's resolve_proxy_target uses, and
        // only when the base URL is on the coordinator's own machine/local
        // network (host_is_local) — a non-local site-declared host 404s so the
        // route stays a local resolver, not an open relay (#118).
        // Base selection stays gateway_url-first, control_url-fallback: no
        // consumer needs control-plane paths distinctly from the gateway plane
        // (decided in #118, closing the open question from #60/#105).
        if let Ok(site) = load_and_validate(site_path) {
            if let Some(entry) = site.host_backend(host, backend) {
                let url = entry
                    .get("gateway_url")
                    .or_else(|| entry.get("control_url"))
                    .and_then(|v| v.as_str());
                if let Some(url) = url {
                    let trimmed = url.trim_end_matches('/');
                    if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                        && crate::render::host_is_local(url)
                    {
                        target = format!("{trimmed}/{tail}");
                    }
                }
            }
        }
    }
    if target.is_empty() {
        return not_found();
    }
    if let Some(q) = uri.query() {
        target.push('?');
        target.push_str(q);
    }

    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .unwrap_or(reqwest::Method::GET);
    let mut req = st.router.proxy_client.request(req_method, &target);
    // Forward content-type only: relaying arbitrary client headers would leak
    // them to engines the caller never named (same rule as the worker proxy).
    if let Some(ct) = headers.get("content-type") {
        req = req.header("content-type", ct);
    }
    if let Some(token) = agent_token {
        req = req.header("X-Cuttle-Token", token);
    }
    if !body.is_empty() {
        req = req.body(body.to_vec());
    }
    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("agent at {target} unreachable: {e}") })),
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

pub fn create_app(
    config: Value,
    litellm_url: impl Into<String>,
    port: u16,
    site_path: Option<PathBuf>,
) -> (AxumRouter, Arc<RouterService>) {
    let router = Arc::new(RouterService::with_sticky_path(
        config,
        litellm_url,
        port,
        resolve_sticky_path(),
    ));
    let state = AppState {
        router: router.clone(),
        site_path,
    };
    let app = AxumRouter::new()
        .route("/route", post(handle_route))
        .route("/healthz", get(handle_healthz))
        .route("/telemetry", get(handle_telemetry))
        .route("/schedule", get(handle_schedule))
        .route("/capacity", get(handle_capacity))
        .route("/pools/{name}/warm", post(handle_pool_warm))
        .route("/reload", post(handle_reload))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/v1/messages", post(handle_messages))
        .route("/v1/messages/count_tokens", post(handle_count_tokens))
        .route("/v1/responses", post(handle_responses))
        .route("/proxy/{*rest}", any(handle_coordinator_proxy))
        .route("/{*tail}", any(handle_passthrough))
        .with_state(state);
    (app, router)
}

pub async fn run_router(
    config: Value,
    litellm_url: &str,
    host: &str,
    port: u16,
    site_path: Option<PathBuf>,
) -> Result<()> {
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
    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    println!("cuttle router on {host}:{port} → {litellm_url}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}


pub(super) fn provider_override(body:&Value)->bool{
    ["api_base","base_url","custom_llm_provider","api_key","fallbacks","model_list","litellm_params","deployment_id","router_settings","azure_endpoint","api_version","extra_body"].iter().any(|k|body.get(k).is_some())
}
