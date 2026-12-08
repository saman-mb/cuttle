use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::time::Duration;

use super::{ensure_v1, Adapter, BackendModel, Capabilities};

pub struct SupervisedAdapter;

#[async_trait]
impl Adapter for SupervisedAdapter {
    fn backend_name(&self) -> &'static str {
        "supervised"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_ensure: true,
            supports_unload: true,
            supervise: true,
        }
    }

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>> {
        let url = format!("{}/models", ensure_v1(base));
        // Close immediately after probing so pooled keep-alives don't make
        // supervised ports look busy when unloading or swapping.
        let resp = client
            .get(&url)
            .header("Connection", "close")
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(anyhow!("HTTP {status} from {url}"));
        }
        let data: Value = resp.json().await?;
        Ok(data
            .get("data")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|m| BackendModel {
                        id: m
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        loaded: true,
                        raw: m.clone(),
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}
