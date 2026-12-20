use anyhow::Result;
use async_trait::async_trait;
use std::time::Duration;

use serde_json::json;

use super::{get_json, post_text, quote, Adapter, BackendActivity, BackendModel, Capabilities};

pub struct LlamaSwapAdapter;

pub(crate) async fn upstream_slots(
    client: &reqwest::Client,
    base: &str,
    model_id: &str,
) -> Result<serde_json::Value> {
    let url = format!("{base}/upstream/{}/slots", quote(model_id));
    get_json(client, &url, Duration::from_secs(2)).await
}

// The launch context may be shared across slots. The upstream chooses the
// slot, so only the smallest reported window is safe.
pub(crate) fn slot_context(slots: &[serde_json::Value]) -> Option<u64> {
    slots.iter().filter_map(|s| s["n_ctx"].as_u64()).filter(|&n| n > 0).min()
}

#[async_trait]
impl Adapter for LlamaSwapAdapter {
    fn backend_name(&self) -> &'static str {
        "llama_swap"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_ensure: false,
            supports_unload: true,
            supervise: false,
        }
    }

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>> {
        let url = format!("{}/running", base.trim_end_matches('/'));
        let data = get_json(client, &url, Duration::from_secs(2)).await?;
        let mut out = Vec::new();
        if let Some(arr) = data.get("running").and_then(|v| v.as_array()) {
            for m in arr {
                let id = m
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let loaded = m.get("state").and_then(|v| v.as_str()) == Some("ready");
                out.push(BackendModel {
                    id,
                    loaded,
                    raw: m.clone(),
                    ..Default::default()
                });
            }
        }
        Ok(out)
    }

    async fn available(&self, client: &reqwest::Client, base: &str) -> Result<Vec<String>> {
        let url = format!("{}/v1/models", base.trim_end_matches('/'));
        let data = get_json(client, &url, Duration::from_secs(2)).await?;
        Ok(data
            .get("data")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// llama-swap load: the proxy itself has no `/slots` route (#99); each
    /// running model's upstream llama-server is probed at
    /// `GET /upstream/<model_id>/slots`. A slot is busy when it carries a
    /// non-empty `task` (older servers report `is_processing`).
    /// `raw["models"][*].id` / `active_requests` is load-bearing: sweep and
    /// runtime (`active_model_ids`) read it to find busy models. A failed
    /// per-model probe skips that model (unknown, not counted); if every
    /// probe fails or nothing is running, degrade to `Ok(None)`.
    async fn activity(&self, client: &reqwest::Client, base: &str) -> Result<Option<BackendActivity>> {
        let base = base.trim_end_matches('/');
        let Ok(data) = get_json(client, &format!("{base}/running"), Duration::from_secs(2)).await
        else {
            return Ok(None);
        };
        let Some(running) = data.get("running").and_then(|v| v.as_array()) else {
            return Ok(None);
        };
        let mut models = Vec::new();
        let mut total_busy = 0u64;
        for m in running {
            let Some(id) = m.get("model").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(slots) = upstream_slots(client, base, id).await else {
                continue;
            };
            let Some(arr) = slots.as_array() else {
                continue;
            };
            // Missing or malformed slots cannot prove that a model is idle.
            if arr.is_empty() {
                continue;
            }
            let Some(busy) = arr.iter().try_fold(0u64, |n, slot| {
                let tasks = slot.get("task").and_then(|t| t.as_array());
                let processing = slot.get("is_processing").and_then(|v| v.as_bool());
                if tasks.is_none() && processing.is_none() {
                    return None;
                }
                Some(n + u64::from(processing == Some(true) || tasks.is_some_and(|t| !t.is_empty())))
            }) else {
                continue;
            };
            total_busy += busy;
            let mut model = json!({ "id": id, "active_requests": busy });
            if let Some(limit) = slot_context(arr) {
                model["slot_context"] = json!(limit);
            }
            models.push(model);
        }
        if models.is_empty() {
            return Ok(None);
        }
        Ok(Some(BackendActivity {
            active_requests: total_busy,
            raw: json!({ "slots_busy": total_busy, "models": models }),
            ..Default::default()
        }))
    }

    async fn unload(&self, client: &reqwest::Client, base: &str, model_id: &str) -> Result<()> {
        let url = format!(
            "{}/api/models/unload/{}",
            base.trim_end_matches('/'),
            quote(model_id)
        );
        post_text(client, &url, Duration::from_secs(30)).await?;
        Ok(())
    }
}
