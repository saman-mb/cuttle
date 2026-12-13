//! Busy-refusal guards (issue #16 / #23): distinguishing transient-busy
//! controller refusals from permanent ones, and stamping a `reason` onto
//! refusal payloads. Split out of `server.rs` (issue #63); pure move,
//! behavior unchanged.

use serde_json::{json, Value};

/// Issue #16: distinguishes a transient-busy 409 from the controller from a
/// permanent refusal. Busy refusals carry `status: "busy"`, an `error` string
/// starting with "busy" (oMLX solo-model / cannot-evict), or a non-empty
/// `busy_models` list. Permanent 409s (`insufficient memory`,
/// `no_controllable_placement`, `unavailable`, `host_memory_cap`) never clear
/// by waiting and must not be retried.
/// Issue #23: a refusal payload must carry a `reason` beside the error
/// string so clients never reconstruct why a request was refused. Derived
/// from `error.message` (object form) or the top-level `error` string;
/// an existing `reason` is never overwritten.
pub(crate) fn with_refusal_reason(mut payload: Value) -> Value {
    if payload.get("reason").and_then(|r| r.as_str()).is_some() {
        return payload;
    }
    let reason = match payload.get("error") {
        Some(Value::Object(err)) => err
            .get("message")
            .and_then(|m| m.as_str())
            .map(str::to_string),
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    if let Some(reason) = reason {
        payload["reason"] = json!(reason);
    }
    payload
}

pub(crate) fn ensure_refusal_is_busy(payload: &Value) -> bool {
    if payload.get("status").and_then(|v| v.as_str()) == Some("busy") {
        return true;
    }
    if payload
        .get("error")
        .and_then(|v| v.as_str())
        .is_some_and(|e| e.starts_with("busy"))
    {
        return true;
    }
    payload
        .get("busy_models")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
}
