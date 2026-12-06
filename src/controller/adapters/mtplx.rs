use anyhow::Result;
use async_trait::async_trait;
use std::time::Duration;

use super::{get_json, Adapter, BackendModel, Capabilities};

pub struct MtplxAdapter;

#[async_trait]
impl Adapter for MtplxAdapter {
    fn backend_name(&self) -> &'static str {
        "mtplx"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_ensure: false,
            supports_unload: false,
            supervise: false,
        }
    }

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>> {
        let url = format!("{}/v1/models", base.trim_end_matches('/'));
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
                        loaded: true,
                        raw: m.clone(),
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}
