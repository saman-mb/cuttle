use anyhow::Result;
use async_trait::async_trait;
use serde_json::json;
use std::collections::HashSet;
use std::time::Duration;

use super::{get_json, strip_v1, Adapter, BackendModel, Capabilities};

pub struct OllamaAdapter;

#[async_trait]
impl Adapter for OllamaAdapter {
    fn backend_name(&self) -> &'static str {
        "ollama"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_ensure: false,
            supports_unload: true,
            supervise: false,
        }
    }

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>> {
        let root = strip_v1(base);
        let tags = get_json(client, &format!("{root}/api/tags"), Duration::from_secs(3)).await?;
        let ps = get_json(client, &format!("{root}/api/ps"), Duration::from_secs(3))
            .await
            .ok();
        let loaded: HashSet<String> = ps
            .as_ref()
            .and_then(|p| p.get("models"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        m.get("model")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut out = Vec::new();
        if let Some(arr) = tags.get("models").and_then(|v| v.as_array()) {
            for m in arr {
                let id = m
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if id.is_empty() {
                    continue;
                }
                let size_bytes = m.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                out.push(BackendModel {
                    loaded: loaded.contains(&id),
                    id,
                    size_bytes,
                    raw: m.clone(),
                    ..Default::default()
                });
            }
        }
        Ok(out)
    }

    async fn unload(&self, client: &reqwest::Client, base: &str, model_id: &str) -> Result<()> {
        let url = format!("{}/api/generate", strip_v1(base));
        client
            .post(&url)
            .timeout(Duration::from_secs(180))
            .json(&json!({ "model": model_id, "keep_alive": 0 }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}
