use anyhow::Result;
use async_trait::async_trait;
use std::time::Duration;

use serde_json::json;

use super::{get_json, post_text, quote, Adapter, BackendActivity, BackendModel, Capabilities};

pub struct LlamaSwapAdapter;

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

    /// llama.cpp slot load: `GET /slots` lists the server's slots; a slot is
    /// busy when it carries a `task` (older servers report `is_processing`).
    /// llama_swap placement decisions never depend on this figure, so any
    /// probe failure — including a server without the endpoint — degrades to
    /// `Ok(None)` rather than an error.
    async fn activity(&self, client: &reqwest::Client, base: &str) -> Result<Option<BackendActivity>> {
        let url = format!("{}/slots", base.trim_end_matches('/'));
        let Ok(data) = get_json(client, &url, Duration::from_secs(2)).await else {
            return Ok(None);
        };
        let Some(arr) = data.as_array() else {
            return Ok(None);
        };
        let busy = arr
            .iter()
            .filter(|slot| {
                slot.get("task").and_then(|t| t.as_array()).is_some_and(|t| !t.is_empty())
                    || slot
                        .get("is_processing")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
            })
            .count();
        Ok(Some(BackendActivity {
            active_requests: busy as u64,
            raw: json!({ "slots_total": arr.len(), "slots_busy": busy }),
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
