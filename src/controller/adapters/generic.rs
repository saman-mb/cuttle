use anyhow::Result;
use async_trait::async_trait;
use std::time::Duration;

use super::{ensure_v1, get_json, Adapter, BackendModel, Capabilities};

pub struct GenericAdapter;

#[async_trait]
impl Adapter for GenericAdapter {
    fn backend_name(&self) -> &'static str {
        "generic"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_ensure: false,
            supports_unload: false,
            supervise: false,
        }
    }

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>> {
        let url = format!("{}/models", ensure_v1(base));
        let data = get_json(client, &url, Duration::from_secs(2)).await?;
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
                        loaded: false,
                        raw: m.clone(),
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}
