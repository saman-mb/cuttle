pub mod generic;
pub mod llama_swap;
pub mod lmstudio;
pub mod mtplx;
pub mod ollama;
pub mod omlx;
pub mod supervised;
pub mod vllm;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BackendModel {
    pub id: String,
    pub loaded: bool,
    pub loading: bool,
    pub size_bytes: u64,
    pub last_access: Option<Value>,
    pub pinned: bool,
    pub is_default: bool,
    pub raw: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendActivity {
    pub used_bytes: u64,
    pub max_bytes: u64,
    /// The engine's eviction threshold (oMLX memory_pressure.soft_bytes).
    /// Loads must stay under this, not under max_bytes: the engine starts
    /// evicting serving models the moment usage crosses it.
    pub soft_bytes: u64,
    pub active_requests: u64,
    pub pressure: String,
    pub raw: Value,
}

impl Default for BackendActivity {
    fn default() -> Self {
        Self {
            used_bytes: 0,
            max_bytes: 0,
            soft_bytes: 0,
            active_requests: 0,
            pressure: "ok".to_string(),
            raw: Value::Object(Default::default()),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Capabilities {
    pub supports_ensure: bool,
    pub supports_unload: bool,
    pub supervise: bool,
}

#[async_trait]
pub trait Adapter: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>>;

    async fn available(&self, client: &reqwest::Client, base: &str) -> Result<Vec<String>> {
        let items = self.models(client, base).await?;
        Ok(items.into_iter().map(|m| m.id).collect())
    }

    /// Engine-reported load/activity signal (memory figures, request counts,
    /// pressure). `Ok(None)` means the engine cannot report — callers must
    /// treat that as "no signal", never as zero. Engines whose activity is
    /// decision-critical (oMLX: eviction ceilings) propagate probe errors;
    /// engines where absence is routine (llama_swap, lmstudio) map failures
    /// to `Ok(None)` instead.
    async fn activity(&self, _client: &reqwest::Client, _base: &str) -> Result<Option<BackendActivity>> {
        Ok(None)
    }

    async fn load(&self, _client: &reqwest::Client, _base: &str, _model_id: &str) -> Result<()> {
        Err(anyhow!(
            "backend '{}' does not support explicit load",
            self.backend_name()
        ))
    }

    async fn unload(&self, _client: &reqwest::Client, _base: &str, _model_id: &str) -> Result<()> {
        Err(anyhow!(
            "backend '{}' does not support explicit unload",
            self.backend_name()
        ))
    }

    /// Persist a per-model context window where the engine supports it.
    async fn set_context(
        &self,
        _client: &reqwest::Client,
        _base: &str,
        _model_id: &str,
        _context: u64,
    ) -> Result<()> {
        Err(anyhow!(
            "backend '{}' does not support context settings",
            self.backend_name()
        ))
    }

    /// Persist a per-model thinking/reasoning token budget where supported.
    async fn set_thinking_budget(
        &self,
        _client: &reqwest::Client,
        _base: &str,
        _model_id: &str,
        _tokens: u64,
    ) -> Result<()> {
        Err(anyhow!(
            "backend '{}' does not support thinking budget settings",
            self.backend_name()
        ))
    }
}

pub fn adapter_for(name: &str) -> Box<dyn Adapter> {
    match crate::probe::backend_kind(name) {
        "omlx" => Box::new(omlx::OmlxAdapter),
        "llama_swap" => Box::new(llama_swap::LlamaSwapAdapter),
        "mtplx" => Box::new(mtplx::MtplxAdapter),
        "ollama" => Box::new(ollama::OllamaAdapter),
        "lmstudio" => Box::new(lmstudio::LmStudioAdapter),
        "vllm" => Box::new(vllm::VllmAdapter),
        "supervised" => Box::new(supervised::SupervisedAdapter),
        _ => Box::new(generic::GenericAdapter),
    }
}

pub fn strip_v1(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    trimmed
        .strip_suffix("/v1")
        .unwrap_or(trimmed)
        .to_string()
}

pub fn ensure_v1(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

pub fn quote(model_id: &str) -> String {
    urlencoding::encode(model_id).into_owned()
}

pub fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub async fn get_json(client: &reqwest::Client, url: &str, timeout: Duration) -> Result<Value> {
    let resp = client
        .get(url)
        .timeout(timeout)
        .send()
        .await?
        .error_for_status()?;
    Ok(resp.json::<Value>().await?)
}

pub async fn post_json(client: &reqwest::Client, url: &str, timeout: Duration) -> Result<Value> {
    let resp = client
        .post(url)
        .timeout(timeout)
        .send()
        .await?
        .error_for_status()?;
    let bytes = resp.bytes().await?;
    if bytes.is_empty() {
        Ok(Value::Object(Default::default()))
    } else {
        Ok(serde_json::from_slice(&bytes)?)
    }
}

pub async fn put_json(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value> {
    let resp = client
        .put(url)
        .json(body)
        .timeout(timeout)
        .send()
        .await?
        .error_for_status()?;
    let bytes = resp.bytes().await?;
    if bytes.is_empty() {
        Ok(Value::Object(Default::default()))
    } else {
        Ok(serde_json::from_slice(&bytes)?)
    }
}

pub async fn post_text(client: &reqwest::Client, url: &str, timeout: Duration) -> Result<String> {
    let resp = client
        .post(url)
        .timeout(timeout)
        .send()
        .await?
        .error_for_status()?;
    Ok(resp.text().await?)
}
