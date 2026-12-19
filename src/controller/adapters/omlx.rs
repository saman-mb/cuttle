use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::time::Duration;

use super::{
    get_json, is_truthy, post_json, put_json, quote, Adapter, BackendActivity, BackendModel,
    Capabilities,
};

pub struct OmlxAdapter;

// oMLX reports full checkpoint size even when a table stays on disk.
// Only use its RAM estimate for a supported, enabled or forced mapping.
fn model_memory_bytes(model: &Value) -> u64 {
    if let Some(actual) = model["actual_size"].as_u64().filter(|&n| n > 0) {
        return actual;
    }
    model.as_object().into_iter().flatten().filter_map(|(key, value)| {
        let prefix = key.strip_suffix("_mmap_bytes")?;
        let flag = format!("{prefix}_ssd_offload");
        let supported = model[format!("{flag}_supported")] == true;
        let active = model[format!("{flag}_forced")] == true || model["settings"][&flag] == true;
        value.as_u64().filter(|&n| n > 0 && supported && active)
    }).max().unwrap_or_else(|| model["estimated_size"].as_u64().unwrap_or(0))
}

#[async_trait]
impl Adapter for OmlxAdapter {
    fn backend_name(&self) -> &'static str {
        "omlx"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_ensure: true,
            supports_unload: true,
            supervise: false,
        }
    }

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>> {
        let url = format!("{}/admin/api/models", base.trim_end_matches('/'));
        let data = get_json(client, &url, Duration::from_secs(3)).await?;
        let mut out = Vec::new();
        if let Some(arr) = data.get("models").and_then(|v| v.as_array()) {
            for m in arr {
                let id = m
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let loaded = m.get("loaded").is_some_and(is_truthy);
                let loading = m.get("is_loading").is_some_and(is_truthy);
                let size_bytes = model_memory_bytes(m);
                let last_access = m.get("last_access").filter(|v| !v.is_null()).cloned();
                let pinned = m.get("pinned").is_some_and(is_truthy);
                let is_default = m.get("is_default").is_some_and(is_truthy);
                out.push(BackendModel {
                    id,
                    loaded,
                    loading,
                    size_bytes,
                    last_access,
                    pinned,
                    is_default,
                    raw: m.clone(),
                });
            }
        }
        Ok(out)
    }

    /// oMLX always reports activity (its admin endpoint is the source of the
    /// eviction ceilings the ensure/sweep paths depend on), so probe errors
    /// propagate instead of degrading to `Ok(None)` — those paths are
    /// fail-closed on a missing activity figure.
    async fn activity(&self, client: &reqwest::Client, base: &str) -> Result<Option<BackendActivity>> {
        let url = format!("{}/admin/api/activity", base.trim_end_matches('/'));
        let data = get_json(client, &url, Duration::from_secs(3)).await?;
        let active = data
            .get("active_models")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        let used_bytes = active
            .get("model_memory_used")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let max_bytes = active
            .get("model_memory_max")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let soft_bytes = active
            .get("memory_pressure")
            .and_then(|mp| mp.get("soft_bytes"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let active_requests = active
            .get("total_active_requests")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let pressure = active
            .get("memory_pressure")
            .and_then(|mp| mp.get("pressure_level"))
            .and_then(|v| v.as_str())
            .unwrap_or("ok")
            .to_string();
        Ok(Some(BackendActivity {
            used_bytes,
            max_bytes,
            soft_bytes,
            active_requests,
            pressure,
            raw: active,
        }))
    }

    async fn load(&self, client: &reqwest::Client, base: &str, model_id: &str) -> Result<()> {
        let url = format!(
            "{}/admin/api/models/{}/load",
            base.trim_end_matches('/'),
            quote(model_id)
        );
        post_json(client, &url, Duration::from_secs(180)).await?;
        Ok(())
    }

    async fn unload(&self, client: &reqwest::Client, base: &str, model_id: &str) -> Result<()> {
        let url = format!(
            "{}/admin/api/models/{}/unload",
            base.trim_end_matches('/'),
            quote(model_id)
        );
        post_json(client, &url, Duration::from_secs(180)).await?;
        Ok(())
    }

    async fn set_context(
        &self,
        client: &reqwest::Client,
        base: &str,
        model_id: &str,
        context: u64,
    ) -> Result<()> {
        let url = format!(
            "{}/admin/api/models/{}/settings",
            base.trim_end_matches('/'),
            quote(model_id)
        );
        let body = serde_json::json!({ "max_context_window": context });
        put_json(client, &url, &body, Duration::from_secs(5)).await?;
        Ok(())
    }

    async fn set_thinking_budget(
        &self,
        client: &reqwest::Client,
        base: &str,
        model_id: &str,
        tokens: u64,
    ) -> Result<()> {
        let url = format!(
            "{}/admin/api/models/{}/settings",
            base.trim_end_matches('/'),
            quote(model_id)
        );
        let body = if tokens == 0 {
            serde_json::json!({ "thinking_budget_enabled": false })
        } else {
            serde_json::json!({
                "thinking_budget_enabled": true,
                "thinking_budget_tokens": tokens,
            })
        };
        put_json(client, &url, &body, Duration::from_secs(5)).await?;
        Ok(())
    }
}
