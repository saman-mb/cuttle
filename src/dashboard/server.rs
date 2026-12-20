use anyhow::Result;
use axum::{
    extract::{Path as AxumPath, State},
    http::{header, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use serde_yaml_ng::{Mapping, Value as YamlValue};
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use crate::assets::{DashboardStatic, DashboardTemplates};
use crate::controller::adapters::adapter_for;
use crate::daemon::shutdown_signal;
use crate::dashboard::config::{
    parse_and_validate, read_config, ConfigError,
};
use crate::proc;

fn model_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:@/-]*$").expect("valid regex"))
}

#[derive(Debug, Default, Clone)]
struct SiteCache {
    models: Value,
    routing: Value,
    hosts: Value,
}

pub struct DashboardService {
    pub controller_url: String,
    pub litellm_url: String,
    pub router_url: String,
    pub site_path: Option<PathBuf>,
    client: reqwest::Client,
    cache: RwLock<SiteCache>,
    /// Epoch seconds of the last successful controller `/state` fetch, so the
    /// page payload can report how stale the fleet numbers are.
    last_state_ok: RwLock<Option<f64>>,
}

impl DashboardService {
    pub fn new(
        controller_url: impl Into<String>,
        litellm_url: impl Into<String>,
        router_url: impl Into<String>,
        site_path: Option<PathBuf>,
    ) -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("dashboard client");
        Self {
            controller_url: controller_url.into().trim_end_matches('/').to_string(),
            litellm_url: litellm_url.into().trim_end_matches('/').to_string(),
            router_url: router_url.into().trim_end_matches('/').to_string(),
            site_path,
            client,
            cache: RwLock::new(SiteCache {
                models: json!({}),
                routing: json!({}),
                hosts: json!({}),
            }),
            last_state_ok: RwLock::new(None),
        }
    }

    pub async fn load_site_models(&self) {
        let Some(path) = &self.site_path else {
            return;
        };
        if !path.exists() {
            return;
        }
        let Ok(cfg) = read_config(path) else {
            return;
        };
        let to_json = |k: &str| {
            cfg.data
                .get(k)
                .and_then(|v| serde_json::to_value(v).ok())
                .unwrap_or_else(|| json!({}))
        };
        let mut guard = self.cache.write().await;
        guard.models = to_json("models");
        if let Some(models) = guard.models.as_object_mut() {
            for (name, model) in models {
                if model.is_object() {
                    model["display_name"] = json!(crate::model_get::fleet_label(name, &model["placements"]));
                }
            }
        }
        guard.routing = to_json("routing");
        guard.hosts = to_json("hosts");
        if let Some(routing) = guard.routing.as_object_mut() {
            routing.remove("api_key");
        }
    }

    fn controller(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        crate::credentials::controller(request, self.site_path.as_deref())
    }

    fn router(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.site_path.as_deref().and_then(|p| crate::schema::load_site(p).ok()) {
            Some(site) => crate::credentials::router(request, &site),
            None => request,
        }
    }

    pub async fn get_state(&self) -> Value {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut state = json!({
            "ts": ts,
            "hosts": {},
            "router": Value::Null,
            "models": [],
        });

        if let Ok(resp) = self.controller(self.client.get(format!("{}/state", self.controller_url)))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(ctrl) = resp.json::<Value>().await {
                    *self.last_state_ok.write().await = Some(ts);
                    if let Some(obj) = state.as_object_mut() {
                        obj.insert(
                            "hosts".into(),
                            ctrl.get("backends").cloned().unwrap_or_else(|| json!({})),
                        );
                        obj.insert(
                            // Pass-through for wave 4: per-host `health` and
                            // `down_since` ride on the controller's nodes map.
                            "nodes".into(),
                            ctrl.get("nodes").cloned().unwrap_or_else(|| json!({})),
                        );
                        obj.insert(
                            "idle_minutes".into(),
                            ctrl.get("idle_minutes").cloned().unwrap_or_else(|| json!(15)),
                        );
                    }
                }
            } else {
                state["controller"] = json!(format!("HTTP {}", resp.status().as_u16()));
            }
        } else if let Some(obj) = state.as_object_mut() {
            obj.insert("controller".into(), json!("unreachable"));
        }

        if let Ok(resp) = self.router(self.client.get(format!("{}/healthz", self.router_url)))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(r) = resp.json::<Value>().await {
                    state["router"] = r;
                }
            } else {
                state["router"] = json!({ "error": format!("HTTP {}", resp.status().as_u16()) });
            }
        }

        if let Ok(resp) = self.controller(self.client.get(format!("{}/v1/models", self.litellm_url)))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(data) = resp.json::<Value>().await {
                    let ids: Vec<String> = data
                        .get("data")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|m| {
                                    m.get("id").and_then(|v| v.as_str()).map(ToString::to_string)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    state["models"] = json!(ids);
                }
            }
        }

        // Honest freshness: when the controller data was last successfully
        // fetched, and how old that is right now.
        let last_ok = *self.last_state_ok.read().await;
        state["lastUpdated"] = match last_ok {
            Some(t) => json!({ "ts": t, "age": human_age_secs(ts - t) }),
            None => json!({ "ts": Value::Null, "age": Value::Null }),
        };

        state
    }

    pub async fn action(&self, name: &str, payload: &Value) -> Value {
        match name {
            "unload" => {
                let model = payload.get("model").and_then(|v| v.as_str()).unwrap_or("");
                match self.controller(self.client.post(format!("{}/unload", self.controller_url)))
                    .query(&[("model", model)])
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let st = resp.status().as_u16();
                        let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                        json!({ "status": st, "body": body })
                    }
                    Err(e) => json!({ "status": 502, "body": { "error": e.to_string() } }),
                }
            }
            "ensure" => {
                let model = payload.get("model").and_then(|v| v.as_str()).unwrap_or("");
                let wait = payload
                    .get("wait_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(6000);
                let timeout_s = ((wait as f64 / 1000.0).max(10.0)) + 5.0;
                match self.controller(self.client.post(format!("{}/ensure", self.controller_url)))
                    .query(&[("model", model), ("wait_ms", &wait.to_string())])
                    .timeout(Duration::from_secs_f64(timeout_s))
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let st = resp.status().as_u16();
                        let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                        json!({ "status": st, "body": body })
                    }
                    Err(e) => json!({ "status": 502, "body": { "error": e.to_string() } }),
                }
            }
            "sweep" => {
                let idle = payload
                    .get("idle_minutes")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                match self.controller(self.client.post(format!("{}/sweep", self.controller_url)))
                    .query(&[("idle_minutes", &idle.to_string())])
                    .timeout(Duration::from_secs(30))
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let st = resp.status().as_u16();
                        let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                        json!({ "status": st, "body": body })
                    }
                    Err(e) => json!({ "status": 502, "body": { "error": e.to_string() } }),
                }
            }
            "unload-all" => {
                match self.controller(self.client.post(format!("{}/unload-all", self.controller_url)))
                    .timeout(Duration::from_secs(60))
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let st = resp.status().as_u16();
                        let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                        json!({ "status": st, "body": body })
                    }
                    Err(e) => json!({ "status": 502, "body": { "error": e.to_string() } }),
                }
            }
            "route-test" => {
                let prompt = payload.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
                match self.router(self.client.post(format!("{}/route", self.router_url)))
                    .json(&json!({ "prompt": prompt }))
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let st = resp.status().as_u16();
                        let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                        json!({ "status": st, "body": body })
                    }
                    Err(e) => json!({ "status": 502, "body": { "error": e.to_string() } }),
                }
            }
            "mtplx-start" => {
                let model = payload.get("model").and_then(|v| v.as_str()).unwrap_or("");
                let bin = proc::home_dir().join(".mtplx").join("bin").join("mtplx");
                match Command::new(bin)
                    .args([
                        "serve",
                        "--model",
                        model,
                        "--host",
                        "127.0.0.1",
                        "--port",
                        "8004",
                        "--no-auth",
                        "--yes",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(child) => json!({ "status": 202, "body": { "pid": child.id(), "message": "starting" } }),
                    Err(e) => json!({ "status": 500, "body": { "error": e.to_string() } }),
                }
            }
            other => json!({ "status": 400, "body": { "error": format!("unknown action {other}") } }),
        }
    }

    fn reload_status(ok: bool, status: Option<u16>) -> Value {
        if ok {
            json!({ "status": 200, "body": { "ok": true } })
        } else if let Some(status) = status {
            json!({ "status": status, "error": format!("HTTP {status}") })
        } else {
            json!({ "status": 0, "error": "unreachable" })
        }
    }

    pub async fn save_config(&self, text: &str, revision: &str) -> Result<Value, ConfigError> {
        let Some(site_path) = &self.site_path else {
            return Err(ConfigError(vec![
                "dashboard started without --site; editing is unavailable".into(),
            ]));
        };
        let (backup, published, previous) = crate::apply::save_draft(site_path, revision, text, true)
            .map_err(|e| ConfigError(vec![format!("{e:#}")]))?;
        self.load_site_models().await;
        let report = published.activate(&previous, Some(&self.controller_url), Some(&self.router_url))
            .await
            .map_err(|e| ConfigError(vec![format!("saved but apply failed: {e}. Run cuttle apply")]))?;
        Ok(json!({
            "ok": true,
            "backup": backup.map(|p| p.to_string_lossy().into_owned()),
            "restart_required": report.litellm_changed
                && !report.litellm_restarted
                && !report.litellm_restart_failed,
            "litellm_restart_failed": report.litellm_restart_failed,
            "reloads": {
                "controller": Self::reload_status(report.controller_reloaded, report.controller_http_status),
                "router": Self::reload_status(report.router_reloaded, report.router_http_status),
            },
            "apply": {
                "controller_reloaded": report.controller_reloaded,
                "router_reloaded": report.router_reloaded,
                "litellm_restarted": report.litellm_restarted,
                "litellm_restart_failed": report.litellm_restart_failed,
                "litellm_changed": report.litellm_changed,
            },
        }))
    }

    pub async fn save_tiers(&self, tiers: &Value, revision: &str) -> Result<Value, ConfigError> {
        let Some(site_path) = &self.site_path else {
            return Err(ConfigError(vec!["dashboard started without --site".into()]));
        };
        let mut cfg = read_config(site_path)?;
        let tiers_yaml: YamlValue =
            serde_json::from_value(tiers.clone()).map_err(|e| ConfigError(vec![e.to_string()]))?;
        if let Some(root) = cfg.data.as_mapping_mut() {
            let routing_val = root
                .entry(YamlValue::from("routing"))
                .or_insert_with(|| YamlValue::Mapping(Mapping::new()));
            if let Some(r) = routing_val.as_mapping_mut() {
                r.insert(YamlValue::from("tiers"), tiers_yaml);
            }
        }
        let text = crate::cluster_edit::edited_text(&cfg.yaml, &cfg.data)
            .map_err(|e| ConfigError(vec![e.to_string()]))?;
        self.save_config(&text, revision).await
    }

    pub async fn save_policy(&self, policy: &Value, revision: &str) -> Result<Value, ConfigError> {
        let Some(site_path) = &self.site_path else {
            return Err(ConfigError(vec!["dashboard started without --site".into()]));
        };
        let allowed = [
            "idle_minutes",
            "headroom_gb",
            "default_tier",
            "overflow",
            "hysteresis_confidence",
            "fail_open",
        ];
        let mut cfg = read_config(site_path)?;
        if let Some(root) = cfg.data.as_mapping_mut() {
            let routing_val = root
                .entry(YamlValue::from("routing"))
                .or_insert_with(|| YamlValue::Mapping(Mapping::new()));
            if let Some(r) = routing_val.as_mapping_mut() {
                let pol_val = r
                    .entry(YamlValue::from("policy"))
                    .or_insert_with(|| YamlValue::Mapping(Mapping::new()));
                if let (Some(pol_map), Some(input)) = (pol_val.as_mapping_mut(), policy.as_object()) {
                    for (k, v) in input {
                        if allowed.contains(&k.as_str()) {
                            if let Ok(yv) = serde_json::from_value::<YamlValue>(v.clone()) {
                                pol_map.insert(YamlValue::from(k.as_str()), yv);
                            }
                        }
                    }
                }
            }
        }
        let text = crate::cluster_edit::edited_text(&cfg.yaml, &cfg.data)
            .map_err(|e| ConfigError(vec![e.to_string()]))?;
        self.save_config(&text, revision).await
    }

    pub async fn available_models(&self) -> Result<Value, ConfigError> {
        let Some(site_path) = &self.site_path else {
            return Err(ConfigError(vec!["dashboard started without --site".into()]));
        };
        let cfg = read_config(site_path)?;
        let mut known: HashSet<(String, String, String)> = HashSet::new();
        if let Some(models) = cfg.data.get("models").and_then(|v| v.as_mapping()) {
            for (_, mv) in models {
                if let Some(ps) = mv.get("placements").and_then(|v| v.as_sequence()) {
                    for p in ps {
                        let h = p.get("host").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let b = p.get("backend").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let mid = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        known.insert((h, b, mid));
                    }
                }
            }
        }

        let mut found = Vec::new();
        let mut hosts_map = Map::new();
        if let Some(hosts) = cfg.data.get("hosts").and_then(|v| v.as_mapping()) {
            for (hk, hv) in hosts {
                let Some(host) = hk.as_str() else { continue };
                let Some(backends) = hv.get("backend").and_then(|v| v.as_mapping()) else {
                    continue;
                };
                let mut bnames = Vec::new();
                for (bk, bv) in backends {
                    let Some(backend) = bk.as_str() else { continue };
                    bnames.push(backend.to_string());
                    let base = bv
                        .get("control_url")
                        .or_else(|| bv.get("gateway_url"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let adapter = adapter_for(backend);
                    if let Ok(ms) = adapter.models(&self.client, base).await {
                        for m in ms {
                            if known.contains(&(host.to_string(), backend.to_string(), m.id.clone())) {
                                continue;
                            }
                            let mem_gb = if m.size_bytes > 0 {
                                Some(((m.size_bytes as f64 / 1024_f64.powi(3)) * 100.0).round() / 100.0)
                            } else {
                                None
                            };
                            found.push(json!({
                                "host": host,
                                "backend": backend,
                                "model_id": m.id,
                    "suggested_alias": crate::tui::author::sanitize_alias(&m.id),
                                "memory_gb": mem_gb,
                                "loaded": m.loaded,
                            }));
                        }
                    }
                }
                hosts_map.insert(host.to_string(), json!(bnames));
            }
        }


        Ok(json!({
            "models": found,
            "hosts": Value::Object(hosts_map),
        }))
    }

    pub async fn save_model(&self, payload: &Value) -> Result<Value, ConfigError> {
        self.save_model_draft(payload, None).await
    }

    async fn save_model_draft(&self, payload: &Value, expected: Option<&str>) -> Result<Value, ConfigError> {
        let Some(site_path) = &self.site_path else {
            return Err(ConfigError(vec!["dashboard started without --site".into()]));
        };
        let name = payload
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !model_name_regex().is_match(name) {
            return Err(ConfigError(vec![
                "model name must start with a letter or digit and contain no spaces".into(),
            ]));
        }

        let mut cfg = read_config(site_path)?;
        let base = crate::cluster_edit::revision(&cfg.yaml);
        let revision = expected.unwrap_or(&base);
        if cfg
            .data
            .get("models")
            .and_then(|v| v.as_mapping())
            .is_some_and(|m| m.contains_key(YamlValue::from(name)))
        {
            return Err(ConfigError(vec![format!("model '{name}' already exists")]));
        }

        let tiers: Vec<String> = payload
            .get("tiers")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let valid_tiers: HashSet<String> = cfg
            .data
            .get("routing")
            .and_then(|r| r.get("tiers"))
            .and_then(|t| t.as_mapping())
            .map(|m| {
                m.keys()
                    .filter_map(|k| k.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let bad: Vec<String> = tiers
            .iter()
            .filter(|t| !valid_tiers.contains(*t))
            .cloned()
            .collect();
        if !bad.is_empty() {
            return Err(ConfigError(vec![format!(
                "unknown tier(s): {}",
                bad.join(", ")
            )]));
        }

    if payload.get("cloud").is_some() || payload.get("cloud_params").is_some() {return Err(ConfigError(vec!["only local model placements are supported".into()]));}
    let model_json = {
            let host = payload
                .get("host")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let backend = payload
                .get("backend")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let model_id = payload
                .get("model_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if host.is_empty() || backend.is_empty() || model_id.is_empty() {
                return Err(ConfigError(vec![
                    "local models need host, backend, and model_id".into()
                ]));
            }
            let hosts_map = cfg.data.get("hosts").and_then(|v| v.as_mapping());
            let Some(host_val) = hosts_map.and_then(|h| h.get(YamlValue::from(host))) else {
                return Err(ConfigError(vec![format!("unknown host '{host}'")]));
            };
            let has_backend = host_val
                .get("backend")
                .and_then(|v| v.as_mapping())
                .is_some_and(|bm| bm.contains_key(YamlValue::from(backend)));
            if !has_backend {
                return Err(ConfigError(vec![format!(
                    "host '{host}' has no backend '{backend}'"
                )]));
            }
            let mut placement = Map::new();
            placement.insert("host".into(), json!(host));
            placement.insert("backend".into(), json!(backend));
            placement.insert("model_id".into(), json!(model_id));
            if let Some(mf) = payload
                .get("model_file")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                placement.insert("model_file".into(), json!(mf));
            } else if backend == "llama_swap" {
                return Err(ConfigError(vec![
                    "llama-swap placements need model_file".into()
                ]));
            }
            let memory_gb = match payload.get("memory_gb") {
                None | Some(Value::Null) => 1.0,
                Some(v) => v
                    .as_f64()
                    .ok_or_else(|| ConfigError(vec!["memory_gb must be a number".into()]))?,
            };
            if memory_gb <= 0.0 {
                return Err(ConfigError(vec![
                    "memory_gb must be greater than zero".into()
                ]));
            }
            json!({
                "memory_gb": memory_gb,
                "placements": [Value::Object(placement)],
            })
        };

        let model_yaml: YamlValue =
            serde_json::from_value(model_json).map_err(|e| ConfigError(vec![e.to_string()]))?;
        if let Some(root) = cfg.data.as_mapping_mut() {
            let models_val = root
                .entry(YamlValue::from("models"))
                .or_insert_with(|| YamlValue::Mapping(Mapping::new()));
            if let Some(m) = models_val.as_mapping_mut() {
                m.insert(YamlValue::from(name), model_yaml);
            }
            if let Some(tiers_map) = root
                .get_mut(YamlValue::from("routing"))
                .and_then(|r| r.as_mapping_mut())
                .and_then(|r| r.get_mut(YamlValue::from("tiers")))
                .and_then(|t| t.as_mapping_mut())
            {
                for tier in tiers {
                    if let Some(arr) = tiers_map
                        .get_mut(YamlValue::from(tier.as_str()))
                        .and_then(|v| v.as_sequence_mut())
                    {
                        if !arr.iter().any(|x| x.as_str() == Some(name)) {
                            arr.push(YamlValue::from(name));
                        }
                    }
                }
            }
        }

        let text = crate::cluster_edit::edited_text(&cfg.yaml, &cfg.data)
            .map_err(|e| ConfigError(vec![e.to_string()]))?;
        self.save_config(&text, revision).await
    }
}

async fn handle_index() -> impl IntoResponse {
    match DashboardTemplates::get("index.html") {
        Some(file) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            file.data.into_owned(),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "missing index.html").into_response(),
    }
}

/// Human age string for a duration in seconds, e.g. `7s` or `1m30s`.
fn human_age_secs(secs: f64) -> String {
    let secs = secs.max(0.0) as u64;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn mime_for(path: &str) -> &'static str {
    if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".woff2") {
        "font/woff2"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    }
}

async fn handle_static(AxumPath(path): AxumPath<String>) -> impl IntoResponse {
    let clean = path.trim_start_matches('/');
    match DashboardStatic::get(clean) {
        Some(file) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, mime_for(clean))],
            file.data.into_owned(),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn handle_api_state(State(dash): State<Arc<DashboardService>>) -> impl IntoResponse {
    dash.load_site_models().await;
    let mut state = dash.get_state().await;
    let cache = dash.cache.read().await;
    if let Some(obj) = state.as_object_mut() {
        obj.insert("models_meta".into(), cache.models.clone());
        obj.insert("routing".into(), cache.routing.clone());
        obj.insert("site_hosts".into(), cache.hosts.clone());
    }
    (StatusCode::OK, Json(state))
}

async fn handle_api_action(
    State(dash): State<Arc<DashboardService>>,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let result = dash.action(&name, &body).await;
    let st = result
        .get("status")
        .and_then(|v| v.as_u64())
        .and_then(|c| StatusCode::from_u16(c as u16).ok())
        .unwrap_or(StatusCode::OK);
    (st, Json(result))
}

async fn handle_api_config(State(dash): State<Arc<DashboardService>>) -> impl IntoResponse {
    let Some(site_path) = &dash.site_path else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "errors": ["dashboard started without --site"] })),
        );
    };
    match read_config(site_path) {
        Ok(cfg) => {
            let data_json = serde_json::to_value(&cfg.data).unwrap_or_else(|_| json!({}));
            (
                StatusCode::OK,
                Json(json!({
                    "path": cfg.path.to_string_lossy(),
                    "yaml": cfg.yaml,
                    "revision": crate::cluster_edit::revision(&cfg.yaml),
                    "data": data_json,
                })),
            )
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "errors": e.0 }))),
    }
}

fn map_save_res(res: Result<Value, ConfigError>) -> (StatusCode, Json<Value>) {
    match res {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) if e.0.iter().any(|s| s.starts_with("cluster changed")) =>
            (StatusCode::CONFLICT, Json(json!({ "errors": e.0 }))),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "errors": e.0 }))),
    }
}

fn draft_revision(body: &Value) -> &str {
    body.get("revision").and_then(Value::as_str).unwrap_or_default()
}

async fn handle_api_config_save(
    State(dash): State<Arc<DashboardService>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let yaml_text = body.get("yaml").and_then(|v| v.as_str()).unwrap_or("");
    map_save_res(dash.save_config(yaml_text, draft_revision(&body)).await)
}

async fn handle_api_tiers(
    State(dash): State<Arc<DashboardService>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let tiers = body.get("tiers").cloned().unwrap_or_else(|| json!({}));
    map_save_res(dash.save_tiers(&tiers, draft_revision(&body)).await)
}

async fn handle_api_policy(
    State(dash): State<Arc<DashboardService>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let policy = body.get("policy").cloned().unwrap_or_else(|| json!({}));
    map_save_res(dash.save_policy(&policy, draft_revision(&body)).await)
}

async fn handle_api_config_validate(
    State(dash): State<Arc<DashboardService>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(site_path) = &dash.site_path else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "errors": ["dashboard started without --site"] })),
        );
    };
    let yaml_text = body.get("yaml").and_then(|v| v.as_str()).unwrap_or("");
    match parse_and_validate(site_path, yaml_text) {
        Ok(_) => (StatusCode::OK, Json(json!({ "ok": true }))),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "errors": e.0 }))),
    }
}

async fn handle_api_available_models(
    State(dash): State<Arc<DashboardService>>,
) -> impl IntoResponse {
    map_save_res(dash.available_models().await)
}

async fn handle_api_add_model(
    State(dash): State<Arc<DashboardService>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    map_save_res(dash.save_model_draft(&body, Some(draft_revision(&body))).await)
}

pub fn create_app(
    controller_url: &str,
    litellm_url: &str,
    router_url: &str,
    site_path: Option<PathBuf>,
) -> (Router, Arc<DashboardService>) {
    let dash = Arc::new(DashboardService::new(
        controller_url,
        litellm_url,
        router_url,
        site_path,
    ));
    let app = Router::new()
        .route("/", get(handle_index))
        .route("/api/state", get(handle_api_state))
        .route(
            "/api/config",
            get(handle_api_config).post(handle_api_config_save),
        )
        .route("/api/config/validate", post(handle_api_config_validate))
        .route("/api/available-models", get(handle_api_available_models))
        .route("/api/config/model", post(handle_api_add_model))
        .route("/api/config/tiers", post(handle_api_tiers))
        .route("/api/config/policy", post(handle_api_policy))
        .route("/api/action/{name}", post(handle_api_action))
        .route("/static/{*path}", get(handle_static))
        .with_state(dash.clone());
    (app, dash)
}

pub async fn run_dashboard(
    controller_url: &str,
    litellm_url: &str,
    router_url: &str,
    site_path: Option<PathBuf>,
    host: &str,
    port: u16,
) -> Result<()> {
    run_dashboard_with_hook::<fn()>(
        controller_url,
        litellm_url,
        router_url,
        site_path,
        host,
        port,
        None,
    )
    .await
}

pub async fn run_dashboard_with_hook<F: FnOnce()>(
    controller_url: &str,
    litellm_url: &str,
    router_url: &str,
    site_path: Option<PathBuf>,
    host: &str,
    port: u16,
    on_ready: Option<F>,
) -> Result<()> {
    let (app, dash) = create_app(controller_url, litellm_url, router_url, site_path);
    dash.load_site_models().await;
    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    println!("cuttle dashboard on {host}:{port}");
    if let Some(cb) = on_ready {
        cb();
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_age_formats_seconds_and_minutes() {
        assert_eq!(human_age_secs(7.0), "7s");
        assert_eq!(human_age_secs(59.4), "59s");
        assert_eq!(human_age_secs(90.0), "1m30s");
        assert_eq!(human_age_secs(-3.0), "0s");
    }

    #[tokio::test]
    async fn state_payload_marks_unreachable_controller_with_null_last_updated() {
        // Port 1 refuses connections, so every upstream fetch fails fast.
        let dash = DashboardService::new(
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            None,
        );
        let state = dash.get_state().await;
        assert_eq!(state["controller"], json!("unreachable"));
        assert!(state["lastUpdated"]["ts"].is_null());
        assert!(state["lastUpdated"]["age"].is_null());
    }
}
