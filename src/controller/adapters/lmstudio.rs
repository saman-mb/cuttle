use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::time::Duration;

use super::{get_json, is_truthy, post_json, quote, strip_v1, Adapter, BackendModel, Capabilities};

pub struct LmStudioAdapter;

fn entry_is_loaded(entry: &Value) -> bool {
    if entry
        .get("state")
        .and_then(|s| s.get("loaded"))
        .is_some_and(is_truthy)
    {
        return true;
    }
    entry
        .get("loaded_instances")
        .is_some_and(is_truthy)
}

#[async_trait]
impl Adapter for LmStudioAdapter {
    fn backend_name(&self) -> &'static str {
        "lmstudio"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_ensure: false,
            supports_unload: true,
            supervise: false,
        }
    }

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>> {
        let url = format!("{}/api/v0/models", strip_v1(base));
        let data = get_json(client, &url, Duration::from_secs(3)).await?;
        let mut out = Vec::new();
        if let Some(arr) = data.get("data").and_then(|v| v.as_array()) {
            for m in arr {
                let id = m
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if id.is_empty() {
                    continue;
                }
                out.push(BackendModel {
                    id,
                    loaded: entry_is_loaded(m),
                    raw: m.clone(),
                    ..Default::default()
                });
            }
        }
        Ok(out)
    }

    async fn unload(&self, client: &reqwest::Client, base: &str, model_id: &str) -> Result<()> {
        let url = format!("{}/api/v0/models/{}/unload", strip_v1(base), quote(model_id));
        post_json(client, &url, Duration::from_secs(60)).await?;
        Ok(())
    }
}
