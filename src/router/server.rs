use anyhow::Result;
use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router as AxumRouter,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use crate::daemon::shutdown_signal;
use crate::router::config::routing_config;
use crate::router::scheduler::{ClusterScheduler, LeaseGuard, ScheduleRequest};
use crate::router::telemetry::{StreamTracker, TelemetryStore};
use crate::schema::load_and_validate;

pub const HEAVY_KEYWORDS: &[&str] = &[
    "architect",
    "design",
    "strateg",
    "research",
    "refactor",
    "migrat",
    "synthesi",
    "trade-off",
    "cross-repo",
    "novel",
];

#[derive(Debug, Clone)]
pub struct RouterConfig {
    pub controller_url: String,
    pub decisioning_url: String,
    pub decisioning_model: String,
    pub decisioning_api_key: String,
    pub decisioning_api_key_env: String,
    pub tier_order: Vec<String>,
    pub tiers: HashMap<String, Vec<String>>,
    pub criteria: HashMap<String, String>,
    /// SHA-256 of `tier_order`, tier membership, and criteria. Sticky tiers
    /// are cleared on reload when this changes.
    pub routing_hash: String,
    pub default_tier: String,
    pub wait_ms: HashMap<String, u64>,
    /// Issue #16: total wait-and-retry budget (ms) for busy 409s from the
    /// controller `/ensure` guard. 0 disables the retry (refuse immediately).
    pub busy_retry_ms: u64,
    pub fail_open: bool,
    pub model_nodes: HashMap<String, String>,
    /// Declared context window per model. Absent means unknown — never reject.
    pub contexts: HashMap<String, u64>,
    /// Local-only mode: cloud deployments are not rendered and never routed.
    pub local_only: bool,
    pub cloud_models: std::collections::HashSet<String>,
    pub free_models: std::collections::HashSet<String>,
    /// Placement hosts per model, in declaration order. The first host is the
    /// plain deployment name; later hosts are `model@host` aliases.
    pub model_hosts: HashMap<String, Vec<String>>,
    /// Issue #40: tools-bearing / large-conversation floor tier (default "normal").
    pub agentic_floor: Option<String>,
    /// Issue #40: token estimate above which the agentic floor applies.
    pub context_floor_tokens: u64,
    /// Issue #40: request header that can pin a tier explicitly.
    pub tier_header: String,
}

/// Canonical hash of the routing generation sticky tiers are bound to.
/// Map keys are sorted so a reload of the same membership does not clear.
fn routing_fingerprint(
    tier_order: &[String],
    tiers: &HashMap<String, Vec<String>>,
    criteria: &HashMap<String, String>,
) -> String {
    let mut tier_names: Vec<&String> = tiers.keys().collect();
    tier_names.sort_unstable();
    let mut tier_map = serde_json::Map::new();
    for name in tier_names {
        tier_map.insert(name.clone(), json!(tiers[name]));
    }
    let mut criteria_names: Vec<&String> = criteria.keys().collect();
    criteria_names.sort_unstable();
    let mut criteria_map = serde_json::Map::new();
    for name in criteria_names {
        criteria_map.insert(name.clone(), json!(criteria[name]));
    }
    let canonical = json!({
        "criteria": Value::Object(criteria_map),
        "tier_order": tier_order,
        "tiers": Value::Object(tier_map),
    });
    let bytes = serde_json::to_vec(&canonical).expect("routing fingerprint");
    hex::encode(Sha256::digest(bytes))
}

impl RouterConfig {
    pub fn node_for(&self, model: &str) -> String {
        self.model_nodes
            .get(model)
            .cloned()
            .unwrap_or_else(|| "unknown".to_string())
    }

    pub fn from_value(v: &Value) -> Self {
        let env_str = |key: &str| std::env::var(key).ok().filter(|s| !s.is_empty());
        let val_str = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };

        let controller_url = env_str("CONTROLLER_URL")
            .unwrap_or_else(|| val_str("controller_url"))
            .trim_end_matches('/')
            .to_string();
        let decisioning_url = env_str("DECISIONING_URL")
            .unwrap_or_else(|| {
                let d = val_str("decisioning_url");
                if !d.is_empty() {
                    d
                } else {
                    val_str("classifier_url")
                }
            })
            .trim_end_matches('/')
            .to_string();
        let decisioning_model = {
            let d = val_str("decisioning_model");
            if !d.is_empty() {
                d
            } else {
                val_str("classifier_model")
            }
        };

        let tier_order: Vec<String> = v
            .get("tier_order")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let tiers = v
            .get("tiers")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .map(|(k, arr)| {
                        let members = arr
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(ToString::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        (k.clone(), members)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let criteria = v
            .get("criteria")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, val)| Some((k.clone(), val.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let wait_ms = v
            .get("wait_ms")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, val)| Some((k.clone(), val.as_u64()?)))
                    .collect()
            })
            .unwrap_or_default();

        let model_nodes = v
            .get("model_nodes")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, val)| Some((k.clone(), val.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let contexts = v
            .get("contexts")
            .and_then(|x| x.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, val)| Some((k.clone(), val.as_u64()?)))
                    .collect()
            })
            .unwrap_or_default();

        Self {
            controller_url,
            decisioning_url,
            decisioning_model,
            decisioning_api_key: val_str("decisioning_api_key"),
            decisioning_api_key_env: val_str("decisioning_api_key_env"),
            routing_hash: routing_fingerprint(&tier_order, &tiers, &criteria),
            tier_order,
            tiers,
            criteria,
            default_tier: val_str("default_tier"),
            wait_ms,
            busy_retry_ms: v
                .get("busy_retry_ms")
                .and_then(|x| x.as_u64())
                .unwrap_or(1500),
            fail_open: v
                .get("fail_open")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            agentic_floor: v
                .get("routing")
                .and_then(|r| r.get("agentic_floor"))
                .and_then(|x| x.as_str())
                .map(ToString::to_string),
            context_floor_tokens: v
                .get("routing")
                .and_then(|r| r.get("context_floor_tokens"))
                .and_then(|x| x.as_u64())
                .unwrap_or(24_000),
            tier_header: v
                .get("routing")
                .and_then(|r| r.get("tier_header"))
                .and_then(|x| x.as_str())
                .unwrap_or("x-cuttle-tier")
                .to_string(),
            model_nodes,
            contexts,
            local_only: v
                .get("local_only")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            cloud_models: v
                .get("cloud_models")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            free_models: v
                .get("free_models")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            model_hosts: v
                .get("model_hosts")
                .and_then(|x| x.as_object())
                .map(|obj| {
                    obj.iter()
                        .map(|(k, val)| {
                            let hosts = val
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|h| h.as_str().map(ToString::to_string))
                                        .collect()
                                })
                                .unwrap_or_default();
                            (k.clone(), hosts)
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Default)]
struct Counters {
    requests_total: u64,
    auto_routed: u64,
    passthrough: u64,
    preflight_ensure: u64,
    preflight_skip: u64,
    guard_refusals: u64,
    fallbacks_used: u64,
}

#[derive(Debug, Default, Clone)]
struct DecisioningHealth {
    state: Option<String>,
    down_since: Option<Instant>,
    last_probe: Option<Instant>,
}

fn extract_json_object(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Some(v);
        }
    }
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim())
        .and_then(|s| s.strip_suffix("```"))
        .map(|s| s.trim())
        .unwrap_or(trimmed);
    if let Ok(v) = serde_json::from_str::<Value>(unfenced) {
        if v.is_object() {
            return Some(v);
        }
    }
    let start = unfenced.find('{')?;
    let end = unfenced.rfind('}')?;
    if end > start {
        if let Ok(v) = serde_json::from_str::<Value>(&unfenced[start..=end]) {
            if v.is_object() {
                return Some(v);
            }
        }
    }
    None
}

pub struct RouterService {
    pub config: RwLock<RouterConfig>,
    pub litellm_url: String,
    pub port: u16,
    api_client: reqwest::Client,
    proxy_client: reqwest::Client,
    counters: Mutex<Counters>,
    preflight_latencies: Mutex<Vec<f64>>,
    decisioning_health: Mutex<DecisioningHealth>,
    pub decision_log_path: PathBuf,
    pub telemetry: Arc<TelemetryStore>,
    /// Issue #40: sticky tier store (24h TTL, LRU-bounded). Cleared on reload
    /// when the tier/criteria hash changes.
    pub sticky: StickyTiers,
    /// Issue #26: last quota-event write per (model, status), epoch seconds.
    /// A burst of the same cloud 402/429 must not spam the events file; the
    /// controller sweep counts two 429s in its window anyway.
    quota_last_written: Mutex<HashMap<(String, u16), f64>>,
    /// Session-sticky host affinity: `(session_key, model) -> (host, last_seen)`.
    host_affinity: Mutex<HashMap<(String, String), (String, Instant)>>,
    /// Per-model serialization lock held across `/ensure` + `begin_stream` so
    /// simultaneous wave launches observe each other's reserved host slots
    /// instead of thundering-herding a `max_parallel: 1` host.
    ensure_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Deterministic physics-ETC lease scheduler for virtual capability pools.
    pub scheduler: Arc<ClusterScheduler>,
}

/// Issue #26: throttle window for quota-event emission — at most one JSONL
/// line per (model, status) per this many seconds.
const QUOTA_EVENT_THROTTLE_SECS: f64 = 60.0;
const HOST_AFFINITY_TTL: Duration = Duration::from_secs(30 * 60);
const HOST_AFFINITY_CAP: usize = 512;

#[derive(Debug, Clone, Default)]
struct EnsureOutcome {
    host: Option<String>,
    backend: Option<String>,
}

impl RouterService {
    pub fn new(config: Value, litellm_url: impl Into<String>, port: u16) -> Self {
        Self::with_options(
            config,
            litellm_url,
            port,
            Arc::new(TelemetryStore::new_default()),
            None,
        )
    }

    pub fn with_telemetry(
        config: Value,
        litellm_url: impl Into<String>,
        port: u16,
        telemetry: Arc<TelemetryStore>,
    ) -> Self {
        Self::with_options(config, litellm_url, port, telemetry, None)
    }

    pub fn with_sticky_path(
        config: Value,
        litellm_url: impl Into<String>,
        port: u16,
        sticky_path: Option<PathBuf>,
    ) -> Self {
        Self::with_options(
            config,
            litellm_url,
            port,
            Arc::new(TelemetryStore::new_default()),
            sticky_path,
        )
    }

    pub fn with_options(
        config: Value,
        litellm_url: impl Into<String>,
        port: u16,
        telemetry: Arc<TelemetryStore>,
        sticky_path: Option<PathBuf>,
    ) -> Self {
        let api_client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("api_client");
        // No total request timeout for long-running streaming LLM generations!
        let proxy_client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("proxy_client");
        let log_path = std::env::var("CUTTLE_DECISION_LOG")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp/cuttle-decisions.jsonl"));

        Self {
            config: RwLock::new(RouterConfig::from_value(&config)),
            litellm_url: litellm_url.into().trim_end_matches('/').to_string(),
            port,
            api_client,
            proxy_client,
            counters: Mutex::new(Counters::default()),
            preflight_latencies: Mutex::new(Vec::new()),
            decisioning_health: Mutex::new(DecisioningHealth::default()),
            sticky: StickyTiers::with_persistence(
                Duration::from_secs(86_400),
                2048,
                sticky_path,
            ),
            decision_log_path: log_path,
            telemetry,
            quota_last_written: Mutex::new(HashMap::new()),
            host_affinity: Mutex::new(HashMap::new()),
            ensure_locks: Mutex::new(HashMap::new()),
            scheduler: Arc::new(ClusterScheduler::from_router_config(&config)),
        }
    }

    pub async fn apply_config(&self, config: Value) {
        self.scheduler.reload(&config);
        let next = RouterConfig::from_value(&config);
        let mut guard = self.config.write().await;
        let routing_changed = guard.routing_hash != next.routing_hash;
        *guard = next;
        *self.decisioning_health.lock().unwrap() = DecisioningHealth::default();
        // Clear before releasing the write lock so a request that observes the
        // new config cannot still read the previous generation of sticky tiers.
        if routing_changed {
            self.sticky.clear();
        }
    }

    pub async fn decisioning_key(&self) -> String {
        let cfg = self.config.read().await;
        if !cfg.decisioning_api_key.is_empty() {
            return cfg.decisioning_api_key.clone();
        }
        if !cfg.decisioning_api_key_env.is_empty() {
            return std::env::var(&cfg.decisioning_api_key_env).unwrap_or_default();
        }
        String::new()
    }

    pub async fn set_decisioning_credentials(&self, api_key: String, api_key_env: String) {
        let mut cfg = self.config.write().await;
        cfg.decisioning_api_key = api_key;
        cfg.decisioning_api_key_env = api_key_env;
    }

    fn heuristic(cfg: &RouterConfig, prompt: &str) -> String {
        let text = prompt.to_lowercase();
        let words = text.split_whitespace().count();
        let live: Vec<&String> = cfg
            .tier_order
            .iter()
            .filter(|t| cfg.tiers.get(*t).is_some_and(|m| !m.is_empty()))
            .collect();
        if HEAVY_KEYWORDS.iter().any(|k| text.contains(k)) || words > 120 {
            for name in ["extreme", "heavy"] {
                if live.iter().any(|t| t.as_str() == name) {
                    return name.to_string();
                }
            }
            return live
                .last()
                .map(|s| (*s).clone())
                .unwrap_or_else(|| cfg.default_tier.clone());
        }
        if words <= 5 {
            return live
                .first()
                .map(|s| (*s).clone())
                .unwrap_or_else(|| cfg.default_tier.clone());
        }
        cfg.default_tier.clone()
    }

    async fn classify_structured(&self, cfg: &RouterConfig, prompt: &str) -> Option<(String, f64)> {
        let instruction = build_classifier_instruction(cfg);
        let snippet: String = prompt.chars().take(6000).collect();
        let url = format!("{}/chat/completions", cfg.decisioning_url);
        let key = self.decisioning_key().await;

        let mut req = self
            .api_client
            .post(&url)
            .timeout(Duration::from_secs(12))
            .json(&json!({
                "model": cfg.decisioning_model,
                "messages": [{
                    "role": "user",
                    "content": format!("{instruction}\n\nUser request: {snippet}"),
                }],
                "response_format": {"type": "json_object"},
                "chat_template_kwargs": {"enable_thinking": false},
                "max_tokens": 60,
                "temperature": 0,
            }));
        if !key.is_empty() {
            req = req.header("Authorization", format!("Bearer {key}"));
        }

        let mark_down = || {
            let mut h = self.decisioning_health.lock().unwrap();
            h.state = Some("down".to_string());
            if h.down_since.is_none() {
                h.down_since = Some(Instant::now());
            }
        };
        let mark_up = || {
            let mut h = self.decisioning_health.lock().unwrap();
            h.state = Some("up".to_string());
            h.down_since = None;
        };

        let resp = match req.send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(_) | Err(_) => {
                mark_down();
                return None;
            }
        };
        let data: Value = match resp.json().await {
            Ok(d) => d,
            Err(_) => {
                mark_down();
                return None;
            }
        };
        let content = data
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|s| s.as_str())
            .unwrap_or("");
        let parsed: Value = match extract_json_object(content) {
            Some(p) => p,
            None => {
                mark_down();
                return None;
            }
        };
        let tier = parsed
            .get("tier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let confidence = parsed
            .get("confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.7);
        if cfg.criteria.contains_key(&tier) {
            mark_up();
            return Some((tier, confidence));
        }
        for name in cfg.criteria.keys() {
            if tier.contains(name.as_str()) {
                mark_up();
                return Some((name.clone(), confidence));
            }
        }
        mark_down();
        None
    }

    /// Issue #40: classify with an explicit `x-cuttle-tier` header override.
    /// The header wins when it names a configured tier; unknown values are
    /// ignored and the request classifies normally.
    pub async fn classify_for_with_header(
        &self,
        messages: &[Value],
        header_tier: Option<&str>,
    ) -> ClassifyHit {
        self.classify_for_request(messages, false, header_tier).await
    }

    /// Issue #40: classify a whole conversation, honoring an explicit tier
    /// header and agentic/context floors (including top-level `tools`).
    /// Issue #88: a sticky cache hit rides the conversation tier at zero
    /// round-trips; the decisioning model is only called on conversation
    /// start or after a classification failure.
    pub async fn classify_for_request(
        &self,
        messages: &[Value],
        has_body_tools: bool,
        header_tier: Option<&str>,
    ) -> ClassifyHit {
        let cfg = self.config.read().await.clone();
        if let Some(h) = header_tier {
            if cfg.tier_order.iter().any(|t| t == h) {
                return ClassifyHit {
                    tier: h.to_string(),
                    reason: "header".to_string(),
                };
            }
        }
        self.classify_with_cfg(&cfg, messages, has_body_tools).await
    }

    /// Issue #40 / #88: classify a whole conversation. Any turn whose
    /// conversation already has a sticky tier reuses it without contacting the
    /// decisioning model; a conversation with no (unexpired, non-failed) entry
    /// classifies the bounded transcript and stores the result.
    pub async fn classify_for(&self, messages: &[Value]) -> ClassifyHit {
        let cfg = self.config.read().await.clone();
        self.classify_with_cfg(&cfg, messages, false).await
    }

    async fn classify_with_cfg(
        &self,
        cfg: &RouterConfig,
        messages: &[Value],
        has_body_tools: bool,
    ) -> ClassifyHit {
        let key = sticky_key(messages);
        let prompt_key = session_prompt_key(messages);
        let need_tokens = estimate_tokens(
            &messages
                .iter()
                .map(|m| message_text(m.get("content")))
                .collect::<Vec<String>>()
                .join("\n"),
        ) as usize;
        let has_tools = has_body_tools
            || messages.iter().any(|m| {
                m.get("tool_calls")
                    .and_then(|v| v.as_array())
                    .is_some_and(|a| !a.is_empty())
                    || m.get("content")
                        .and_then(|v| v.as_array())
                        .is_some_and(|parts| {
                            parts.iter().any(|p| {
                                p.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                            })
                        })
            });

        // Issue #88: ANY cache hit rides the conversation tier at zero
        // round-trips — the decisioning model is only called on conversation
        // start or after a classification failure. Floors still apply on the
        // ride path (stub continuations included).
        let last_user = messages
            .iter()
            .rev()
            .find(|m| msg_role(m) == Some("user"))
            .map(|m| message_text(m.get("content")))
            .unwrap_or_default();
        let cached_sticky = self
            .sticky
            .get(&key)
            .or_else(|| prompt_key.as_deref().and_then(|pk| self.sticky.get(pk)));
        if let Some((stored, hhmm)) = cached_sticky {
            let (tier, floor_reason) = apply_floors(cfg, need_tokens, has_tools, stored);
            if let Some(r) = floor_reason {
                self.sticky.set(key.clone(), tier.clone());
                if let Some(pk) = prompt_key.clone() {
                    self.sticky.set(pk, tier.clone());
                }
                return ClassifyHit {
                    tier,
                    reason: format!("sticky, first set {hhmm} ({r})"),
                };
            }
            return ClassifyHit {
                tier,
                reason: format!("sticky, first set {hhmm}"),
            };
        }

        let transcript = build_session_classify_context(messages);
        let (tier, _conf, classify_failed) = self.classify_tracked(&transcript).await;

        // If a continuation nudge ("ok", "go ahead", ...) missed sticky cache
        // (e.g. cold cache across machines) in a substantial existing session,
        // avoid downgrading below default_tier based on the short last turn.
        let user_turns = messages
            .iter()
            .filter(|m| msg_role(m) == Some("user"))
            .count();
        let has_prior_asst = messages
            .iter()
            .any(|m| msg_role(m) == Some("assistant"));
        let prior_chars: usize = messages
            .iter()
            .filter(|m| msg_role(m) != Some("system"))
            .map(|m| message_text(m.get("content")).chars().count())
            .sum();
        let mut evaluated_tier = tier;
        let mut stub_floor_applied = false;
        if is_stub_message(&last_user)
            && (has_prior_asst || user_turns > 1)
            && (prior_chars > 200 || user_turns > 2)
            && tier_rank(cfg, &evaluated_tier) < tier_rank(cfg, &cfg.default_tier)
        {
            evaluated_tier = cfg.default_tier.clone();
            stub_floor_applied = true;
        }

        // Floors only raise, never lower; persist the post-floor tier in
        // sticky — but never a failed classification: a heuristic fallback
        // must not poison the session, so the next turn retries (issue #88).
        let (final_tier, reason) = apply_floors(cfg, need_tokens, has_tools, evaluated_tier);
        if !classify_failed {
            self.sticky.set(key, final_tier.clone());
            if let Some(pk) = prompt_key {
                self.sticky.set(pk, final_tier.clone());
            }
        }
        ClassifyHit {
            tier: final_tier,
            reason: match reason {
                Some(r) => format!("classified ({r})"),
                None if stub_floor_applied => "classified (continuation session floor)".to_string(),
                None => "classified".to_string(),
            },
        }
    }

    pub async fn classify(&self, prompt: &str) -> (String, f64) {
        let (tier, confidence, _) = self.classify_tracked(prompt).await;
        (tier, confidence)
    }

    /// Issue #88: like [`classify`], but the third element reports whether the
    /// decisioning model was configured and the structured classification
    /// failed (down, evicted, or unparseable). In that case the returned tier
    /// is only a heuristic fallback and must not be cached as a real
    /// classification.
    async fn classify_tracked(&self, prompt: &str) -> (String, f64, bool) {
        let cfg = self.config.read().await.clone();
        // Local-only mode: a cloud classifier would leak the prompt, which is
        // exactly what the mode forbids. Degrade to the heuristic.
        if cfg.local_only && !crate::render::host_is_local(&cfg.decisioning_url) {
            return (Self::heuristic(&cfg, prompt), 0.5, false);
        }
        if !cfg.decisioning_url.is_empty() && !cfg.decisioning_model.is_empty() {
            // Issue #29: never load an unloaded classifier over a tight or actively
            // serving host (e.g. solo GLM-5.3) where doing so could trigger eviction.
            if self.decisioning_fits_without_eviction(&cfg).await {
                if let Some(hit) = self.classify_structured(&cfg, prompt).await {
                    return (hit.0, hit.1, false);
                }
            }
            return (Self::heuristic(&cfg, prompt), 0.5, true);
        }
        (Self::heuristic(&cfg, prompt), 0.5, false)
    }

    async fn decisioning_fits_without_eviction(&self, cfg: &RouterConfig) -> bool {
        if !crate::render::host_is_local(&cfg.decisioning_url) || cfg.controller_url.is_empty() {
            return true;
        }
        let state_url = format!("{}/state", cfg.controller_url.trim_end_matches('/'));
        let Ok(resp) = self
            .api_client
            .get(&state_url)
            .timeout(Duration::from_millis(400))
            .send()
            .await
        else {
            return true;
        };
        if !resp.status().is_success() {
            return true;
        }
        let Ok(state) = resp.json::<Value>().await else {
            return true;
        };

        fn url_authority(raw: &str) -> String {
            let trimmed = raw
                .trim()
                .trim_start_matches("http://")
                .trim_start_matches("https://");
            trimmed.split('/').next().unwrap_or("").to_ascii_lowercase()
        }

        let dec_auth = url_authority(&cfg.decisioning_url);
        let headroom_gb = state
            .get("headroom_gb")
            .and_then(|v| v.as_f64())
            .unwrap_or(8.0);

        let mut target_backends: Vec<String> = Vec::new();
        let mut dec_mem_gb: Option<f64> = None;

        if let Some(models) = state.get("models").and_then(|v| v.as_object()) {
            for (alias, info) in models {
                let mem = info.get("memory_gb").and_then(|v| v.as_f64());
                let Some(placements) = info.get("placements").and_then(|v| v.as_array()) else {
                    continue;
                };
                for p in placements {
                    let mid = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
                    let matches_model = alias.eq_ignore_ascii_case(&cfg.decisioning_model)
                        || mid.eq_ignore_ascii_case(&cfg.decisioning_model);
                    if !matches_model {
                        continue;
                    }
                    let gw = p.get("gateway_url").and_then(|v| v.as_str()).unwrap_or("");
                    let cu = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
                    let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
                    let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
                    if dec_auth.is_empty()
                        || url_authority(gw) == dec_auth
                        || url_authority(cu) == dec_auth
                    {
                        target_backends.push(format!("{host}/{backend}"));
                        if dec_mem_gb.is_none() {
                            dec_mem_gb = mem;
                        }
                    }
                }
            }
        }

        let Some(backends) = state.get("backends").and_then(|v| v.as_object()) else {
            return true;
        };
        for (bkey, entry) in backends {
            if !target_backends.is_empty() && !target_backends.contains(bkey) {
                continue;
            }
            if target_backends.is_empty() {
                continue;
            }
            let loaded_models = entry
                .get("models")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            // Already resident in memory — safe to call immediately.
            if loaded_models.iter().any(|m| {
                m.get("id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| id.eq_ignore_ascii_case(&cfg.decisioning_model))
            }) {
                return true;
            }
            if loaded_models.is_empty() {
                continue;
            }
            // Classifier is NOT loaded, while another model IS loaded on this backend.
            let active_reqs = entry
                .get("active_requests")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if active_reqs > 0 {
                return false;
            }
            let used_gb = entry.get("used_gb").and_then(|v| v.as_f64()).unwrap_or_else(|| {
                loaded_models
                    .iter()
                    .filter_map(|m| m.get("size_gb").and_then(|v| v.as_f64()))
                    .sum()
            });
            let ceiling_gb = entry
                .get("soft_gb")
                .and_then(|v| v.as_f64())
                .filter(|&v| v > 0.0)
                .or_else(|| {
                    entry
                        .get("max_gb")
                        .and_then(|v| v.as_f64())
                        .filter(|&v| v > 0.0)
                })
                .unwrap_or(0.0);
            if ceiling_gb > 0.0 {
                let needed = dec_mem_gb.unwrap_or(16.0) + headroom_gb;
                if used_gb + needed > ceiling_gb || used_gb > ceiling_gb * 0.60 {
                    return false;
                }
            }
        }
        true
    }

    pub async fn decisioning_status(&self) -> String {
        let (dec_url, dec_model) = {
            let cfg = self.config.read().await;
            (cfg.decisioning_url.clone(), cfg.decisioning_model.clone())
        };
        if dec_url.is_empty() || dec_model.is_empty() {
            return "heuristic".to_string();
        }
        let should_probe = {
            let mut h = self.decisioning_health.lock().unwrap();
            if h.state.as_deref() != Some("down") {
                return "up".to_string();
            }
            let due = h
                .last_probe
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(15));
            if due {
                h.last_probe = Some(Instant::now());
            }
            due
        };

        if should_probe {
            let key = self.decisioning_key().await;
            let url = format!("{}/models", dec_url.trim_end_matches('/'));
            let mut req = self.api_client.get(&url).timeout(Duration::from_secs(2));
            if !key.is_empty() {
                req = req.header("Authorization", format!("Bearer {key}"));
            }
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    if let Ok(data) = resp.json::<Value>().await {
                        let matched = data
                            .get("data")
                            .and_then(|v| v.as_array())
                            .is_some_and(|items| !items.is_empty());
                        if matched {
                            let mut h = self.decisioning_health.lock().unwrap();
                            h.state = Some("up".to_string());
                            h.down_since = None;
                            return "up".to_string();
                        }
                    }
                }
            }
        }
        "down (heuristic fallback)".to_string()
    }

    pub async fn wait_for(&self, model: &str) -> u64 {
        let cfg = self.config.read().await;
        Self::wait_for_cfg(&cfg, model)
    }

    fn wait_for_cfg(cfg: &RouterConfig, model: &str) -> u64 {
        if let Some(&w) = cfg.wait_ms.get(model) {
            return w;
        }
        for tier in &cfg.tier_order {
            if cfg
                .tiers
                .get(tier)
                .is_some_and(|members| members.iter().any(|m| m == model))
            {
                if let Some(&w) = cfg.wait_ms.get(tier) {
                    return w;
                }
            }
        }
        cfg.wait_ms.get("default").copied().unwrap_or(5000)
    }

    /// The deployment name to forward for `model` so litellm serves from the
    /// host the guard approved. Multi-host models use `model@host`; the first
    /// host is the plain name.
    fn pinned_name(cfg: &RouterConfig, model: &str, host: Option<&str>) -> String {
        let Some(host) = host else {
            return model.to_string();
        };
        let multi = cfg
            .model_hosts
            .get(model)
            .map(|hosts| hosts.len() > 1)
            .unwrap_or(false);
        if multi && cfg.model_hosts[model].first().map(String::as_str) != Some(host) {
            format!("{model}@{host}")
        } else {
            model.to_string()
        }
    }

    fn host_inflight_query(telemetry: &TelemetryStore) -> Option<String> {
        let mut parts: Vec<String> = telemetry
            .active_by_node()
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(host, n)| format!("{host}={n}"))
            .collect();
        if parts.is_empty() {
            return None;
        }
        parts.sort();
        Some(parts.join(","))
    }

    async fn preflight(
        &self,
        cfg: &RouterConfig,
        model: &str,
        dry_run: bool,
        preferred_host: Option<&str>,
    ) -> (bool, String, Option<String>) {
        let in_tiers = cfg
            .tiers
            .values()
            .any(|members| members.iter().any(|m| m == model));
        if !in_tiers {
            return (true, "not_in_tiers".to_string(), None);
        }
        let wait = Self::wait_for_cfg(cfg, model);
        if wait == 0 && !dry_run {
            self.counters.lock().unwrap().preflight_skip += 1;
            return (true, "skip".to_string(), None);
        }
        let start = Instant::now();
        let timeout_s = ((wait as f64 / 1000.0).max(2.0)) + 2.0;
        let url = format!("{}/ensure", cfg.controller_url);
        let mut req = self.api_client.post(&url);
        let wait_str = wait.to_string();
        let inflight = Self::host_inflight_query(&self.telemetry);
        if dry_run {
            req = req.query(&[
                ("model", model),
                ("wait_ms", &wait_str),
                ("mode", "check"),
                ("respect_host_cap", "true"),
            ]);
        } else {
            req = req.query(&[
                ("model", model),
                ("wait_ms", &wait_str),
                ("respect_host_cap", "true"),
            ]);
        }
        if let Some(inflight) = inflight.as_deref() {
            req = req.query(&[("inflight", inflight)]);
        }
        if let Some(pref) = preferred_host.filter(|h| !h.is_empty()) {
            req = req.query(&[("preferred_host", pref)]);
        }
        let resp = req
            .timeout(Duration::from_secs_f64(timeout_s))
            .send()
            .await;

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        {
            let mut lats = self.preflight_latencies.lock().unwrap();
            lats.push(elapsed_ms);
            if lats.len() > 100 {
                lats.remove(0);
            }
        }

        match resp {
            Ok(r) if r.status() == reqwest::StatusCode::OK => {
                self.counters.lock().unwrap().preflight_ensure += 1;
                let host = r
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("host").and_then(|h| h.as_str()).map(ToString::to_string));
                (true, "loaded".to_string(), host)
            }
            Ok(r) if r.status() == reqwest::StatusCode::ACCEPTED => {
                let host = r
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("host").and_then(|h| h.as_str()).map(ToString::to_string));
                (true, "loading".to_string(), host)
            }
            Ok(r) => {
                // Issue #23: a busy 409 is named `busy` so route/skip reasons
                // read as causes, not status codes.
                let reason = if r.status() == reqwest::StatusCode::CONFLICT {
                    let payload = r.json::<Value>().await.unwrap_or(Value::Null);
                    if ensure_refusal_is_busy(&payload) {
                        "busy".to_string()
                    } else {
                        "refused".to_string()
                    }
                } else {
                    format!("status_{}", r.status().as_u16())
                };
                (false, reason, None)
            }
            Err(_) => {
                if cfg.fail_open {
                    (true, "fail_open".to_string(), None)
                } else {
                    (false, "controller_unreachable".to_string(), None)
                }
            }
        }
    }

    /// Memory guard for explicitly requested local models: a request that
    /// names a model goes through the same controller `ensure` the auto path
    /// uses, so a second window cannot evict a serving model mid-stream.
    /// Returns the refusal response when the guard blocks the request.
    ///
    /// Issue #16: a busy 409 (stream draining) is transient — the guard
    /// waits it out within `cfg.busy_retry_ms` (default 1500; 0 disables)
    /// instead of refusing outright. Non-busy refusals and other 4xx/5xx are
    /// returned unchanged. The `cfg` snapshot is owned by the caller, so no
    /// config lock is held across the retry sleeps (issue #82 pattern).
    fn ensure_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.ensure_locks.lock().unwrap();
        Arc::clone(
            map.entry(key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn preferred_host(&self, session_key: &str, model: &str) -> Option<String> {
        let mut map = self.host_affinity.lock().unwrap();
        let key = (session_key.to_string(), model.to_string());
        if let Some((host, at)) = map.get(&key) {
            if at.elapsed() < HOST_AFFINITY_TTL {
                return Some(host.clone());
            }
            map.remove(&key);
        }
        None
    }

    fn remember_host(&self, session_key: &str, model: &str, host: &str) {
        let mut map = self.host_affinity.lock().unwrap();
        let now = Instant::now();
        map.insert(
            (session_key.to_string(), model.to_string()),
            (host.to_string(), now),
        );
        if map.len() > HOST_AFFINITY_CAP {
            map.retain(|_, (_, at)| at.elapsed() < HOST_AFFINITY_TTL);
            if map.len() > HOST_AFFINITY_CAP {
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                }
            }
        }
    }

    async fn guard_explicit(
        &self,
        cfg: &RouterConfig,
        model: &str,
        preferred_host: Option<&str>,
    ) -> Result<EnsureOutcome, Response> {
        let in_tiers = cfg
            .tiers
            .values()
            .any(|members| members.iter().any(|m| m == model));
        if !in_tiers {
            return Ok(EnsureOutcome::default());
        }
        let wait = Self::wait_for_cfg(cfg, model);
        if wait == 0 {
            self.counters.lock().unwrap().preflight_skip += 1;
            return Ok(EnsureOutcome::default());
        }
        let timeout_s = ((wait as f64 / 1000.0).max(2.0)) + 2.0;
        let url = format!("{}/ensure", cfg.controller_url);
        let wait_str = wait.to_string();
        let inflight = Self::host_inflight_query(&self.telemetry);
        let build_req = || {
            let mut req = self.api_client.post(&url).query(&[
                ("model", model),
                ("wait_ms", &wait_str),
            ]);
            if let Some(inflight) = inflight.as_deref() {
                req = req.query(&[("inflight", inflight)]);
            }
            if let Some(pref) = preferred_host.filter(|h| !h.is_empty()) {
                req = req.query(&[("preferred_host", pref)]);
            }
            req.timeout(Duration::from_secs_f64(timeout_s))
        };
        let outcome_of = |payload: &Value| EnsureOutcome {
            host: payload
                .get("host")
                .and_then(|h| h.as_str())
                .map(ToString::to_string),
            backend: payload
                .get("backend")
                .and_then(|b| b.as_str())
                .map(ToString::to_string),
        };
        let refuse = |status: reqwest::StatusCode, payload: Value| {
            Err((
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::CONFLICT),
                Json(with_refusal_reason(payload)),
            )
                .into_response())
        };

        let retry_interval = Duration::from_millis(150);
        let mut budget_left = Duration::from_millis(cfg.busy_retry_ms);
        loop {
            let resp = build_req().send().await;
            self.counters.lock().unwrap().preflight_ensure += 1;
            match resp {
                Ok(r) if r.status() == reqwest::StatusCode::OK => {
                    let payload = r.json::<Value>().await.unwrap_or(Value::Null);
                    return Ok(outcome_of(&payload));
                }
                // Still loading on another placement: the forward waits it out.
                Ok(r) if r.status() == reqwest::StatusCode::ACCEPTED => {
                    let payload = r.json::<Value>().await.unwrap_or(Value::Null);
                    return Ok(outcome_of(&payload));
                }
                Ok(r) if r.status() == reqwest::StatusCode::CONFLICT && budget_left > Duration::ZERO => {
                    let status = r.status();
                    let payload = r.json::<Value>().await.unwrap_or(Value::Null);
                    if ensure_refusal_is_busy(&payload) {
                        let nap = retry_interval.min(budget_left);
                        budget_left -= nap;
                        tokio::time::sleep(nap).await;
                        continue;
                    }
                    return refuse(status, payload);
                }
                Ok(r) => {
                    let status = r.status();
                    let payload = r.json::<Value>().await.unwrap_or_else(|_| {
                        json!({ "error": { "message": format!("controller refused {model}") } })
                    });
                    return refuse(status, payload);
                }
                Err(_) if cfg.fail_open => return Ok(EnsureOutcome::default()),
                Err(_) => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({
                            "error": {
                                "message": format!(
                                    "controller unreachable; cannot verify {model} fits memory"
                                ),
                                "type": "guard_unreachable",
                            }
                        })),
                    )
                        .into_response())
                }
            }
        }
    }

    pub async fn pick_model(&self, tier: &str) -> Option<String> {
        self.pick_model_fit(tier, 0).await
    }

    /// Pick a model for the tier that can actually hold `need_tokens`.
    pub async fn pick_model_fit(&self, tier: &str, need_tokens: u64) -> Option<String> {
        self.pick_model_fit_with_host(tier, need_tokens)
            .await
            .map(|(model, _)| model)
    }

    /// Pick a model and the host the controller approved for it.
    pub async fn pick_model_fit_with_host(
        &self,
        tier: &str,
        need_tokens: u64,
    ) -> Option<(String, Option<String>)> {
        self.pick_model_fit_with_host_mode(tier, need_tokens, false)
            .await
    }

    pub async fn pick_model_fit_with_host_mode(
        &self,
        tier: &str,
        need_tokens: u64,
        dry_run: bool,
    ) -> Option<(String, Option<String>)> {
        self.pick_model_fit_with_host_mode_and_skips(tier, need_tokens, dry_run)
            .await
            .0
    }

    /// Issue #23: like [`Self::pick_model_fit_with_host_mode`], but also
    /// reports why each candidate tried before the chosen one was skipped
    /// (model, preflight reason). Candidates filtered out for context fit
    /// never enter the candidate loop, so they are not in this list.
    pub async fn pick_model_fit_with_host_mode_and_skips(
        &self,
        tier: &str,
        need_tokens: u64,
        dry_run: bool,
    ) -> (Option<(String, Option<String>)>, Vec<(String, String)>) {
        let cfg = self.config.read().await.clone();
        let mut skipped = Vec::new();
        for model in tier_candidates(&cfg, tier, need_tokens) {
            let (ok, reason, host) = self.preflight(&cfg, &model, dry_run, None).await;
            if ok {
                return (Some((model, host)), skipped);
            }
            skipped.push((model, reason));
        }
        (None, skipped)
    }

    pub async fn pick_model_fit_with_host_for_session(
        &self,
        tier: &str,
        need_tokens: u64,
        session_key: Option<&str>,
    ) -> Option<(String, Option<String>)> {
        let cfg = self.config.read().await.clone();
        for model in tier_candidates(&cfg, tier, need_tokens) {
            let pref = session_key.and_then(|k| self.preferred_host(k, &model));
            let (ok, _reason, host) = self.preflight(&cfg, &model, false, pref.as_deref()).await;
            if ok {
                if let (Some(k), Some(h)) = (session_key, host.as_deref()) {
                    self.remember_host(k, &model, h);
                }
                return Some((model, host));
            }
        }
        None
    }

    /// Models whose declared window can hold `need_tokens`, in tier order.
    pub fn models_that_fit(&self, cfg: &RouterConfig, need_tokens: u64) -> Vec<String> {
        let mut out = Vec::new();
        for tier in &cfg.tier_order {
            if let Some(members) = cfg.tiers.get(tier) {
                for model in members {
                    if cfg.local_only && cfg.cloud_models.contains(model) {
                        continue;
                    }
                    if !out.contains(model) && model_fits(&cfg.contexts, model, need_tokens) {
                        out.push(model.clone());
                    }
                }
            }
        }
        out
    }

    pub fn log_decision(
        &self,
        prompt: &str,
        tier: &str,
        model: &str,
        preflight: &str,
        fallbacks: &[String],
    ) {
        self.log_decision_with_reason(prompt, tier, model, preflight, fallbacks, None)
    }

    /// Issue #40: every auto-route logs the reason it picked its tier.
    pub fn log_decision_with_reason(
        &self,
        prompt: &str,
        tier: &str,
        model: &str,
        preflight: &str,
        fallbacks: &[String],
        reason: Option<&str>,
    ) {
        let mut hasher = Sha256::new();
        hasher.update(prompt.as_bytes());
        let hash_hex = hex::encode(hasher.finalize());
        let prompt_hash = &hash_hex[..16.min(hash_hex.len())];
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut entry = json!({
            "ts": ts,
            "prompt_hash": prompt_hash,
            "tier": tier,
            "model": model,
            "preflight": preflight,
            "fallbacks": fallbacks,
        });
        if let Some(r) = reason {
            entry["reason"] = json!(r);
        }
        // Issue #81: bound the append-only decision log; rotation failure
        // must not break logging, so the result is intentionally dropped.
        let _ = crate::router::telemetry::rotate_log_if_over_cap(
            &self.decision_log_path,
            crate::router::telemetry::log_cap_bytes(),
        );
        if let Ok(mut fh) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.decision_log_path)
        {
            let _ = writeln!(fh, "{entry}");
        }
    }

    /// Issue #39: record a forward that failed before litellm answered
    /// (upstream connect error or pre-forward guard refusal). Same file and
    /// rotation guard as the routing decision log, strictly best-effort:
    /// every failure is ignored so the record can never delay or replace
    /// the error response.
    pub fn log_forward_failure(&self, model: &str, phase: &str, error: &str) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let entry = json!({
            "ts": ts,
            "event": "forward_failed",
            "model": model,
            "phase": phase,
            "error": error,
        });
        // Issue #81: same size bound and same drop-on-rotation-failure rule.
        let _ = crate::router::telemetry::rotate_log_if_over_cap(
            &self.decision_log_path,
            crate::router::telemetry::log_cap_bytes(),
        );
        if let Ok(mut fh) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.decision_log_path)
        {
            let _ = writeln!(fh, "{entry}");
        }
    }

    /// Issue #26: append one quota event (cloud 402/429) to the run-dir
    /// quota-events JSONL that the controller's `cloud_budget` sweep tails
    /// (`cloud_budget::default_quota_events_path`, `CUTTLE_RUN_DIR`-aware).
    /// Strictly best-effort like `log_forward_failure`: every failure is
    /// ignored so the record can never delay or replace the response.
    /// Throttled to one line per (model, status) per
    /// [`QUOTA_EVENT_THROTTLE_SECS`]; the cloud-model check happens before
    /// this is called, so only cloud quota trouble ever reaches the file.
    pub fn log_quota_event(&self, model: &str, provider: &str, status: u16) {
        if status != 402 && status != 429 {
            return;
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        {
            let mut guard = self.quota_last_written.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&(model.to_string(), status))
                .is_some_and(|last| ts - last < QUOTA_EVENT_THROTTLE_SECS)
            {
                return;
            }
            guard.insert((model.to_string(), status), ts);
        }
        let entry = json!({
            "ts": ts,
            "model": model,
            "provider": provider,
            "status": status,
        });
        let path = crate::cloud_budget::default_quota_events_path();
        if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(fh, "{entry}");
        }
    }

    /// Issue #26: quota-event classification for an upstream response.
    /// Only models the router config declares cloud (`RouterConfig::
    /// cloud_models`, from `models.<name>.cloud: true`) produce events; the
    /// `@host` pin on a requested model is stripped before the check, and
    /// the node from `model_nodes` is recorded as the provider.
    pub async fn note_upstream_quota(&self, requested_model: &str, status: u16) {
        let model = requested_model
            .split('@')
            .next()
            .filter(|m| !m.is_empty())
            .unwrap_or(requested_model);
        let cfg = self.config.read().await;
        if !cfg.cloud_models.contains(model) {
            return;
        }
        let provider = cfg.node_for(model);
        drop(cfg);
        self.log_quota_event(model, &provider, status);
    }

    /// Test/CLI convenience: log with a ClassifyHit's tier+reason.
    pub fn log_decision_for(
        &self,
        hit: &ClassifyHit,
        prompt: &str,
        model: &str,
        preflight: &str,
        fallbacks: &[String],
    ) {
        self.log_decision_with_reason(
            prompt,
            &hit.tier,
            model,
            preflight,
            fallbacks,
            Some(&hit.reason),
        )
    }

    pub async fn route(&self, prompt: &str) -> Value {
        let (tier, confidence) = self.classify(prompt).await;
        self.finish_route(tier, confidence, None, estimate_tokens(prompt))
            .await
    }

    pub async fn route_payload(&self, body: &Value, explicit_tier: Option<&str>) -> Value {
        if let Some(msgs) = body.get("messages").and_then(|v| v.as_array()) {
            if !msgs.is_empty() {
                let has_tools = body
                    .get("has_tools")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || body
                        .get("tools")
                        .and_then(|v| v.as_array())
                        .is_some_and(|t| !t.is_empty());
                let hit = self
                    .classify_for_request(msgs, has_tools, explicit_tier)
                    .await;
                return self
                    .finish_route(hit.tier, 1.0, Some(hit.reason), conversation_need_tokens(msgs))
                    .await;
            }
        }
        let prompt = body.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
        self.route(prompt).await
    }

    async fn finish_route(
        &self,
        tier: String,
        confidence: f64,
        reason: Option<String>,
        need_tokens: u64,
    ) -> Value {
        let cfg = self.config.read().await.clone();
        let (mut picked, tried_skips) = self
            .pick_model_fit_with_host_mode_and_skips(&tier, need_tokens, true)
            .await;
        if picked.is_none() {
            if let Some(last_tier) = cfg.tier_order.last() {
                if let Some(members) = cfg.tiers.get(last_tier) {
                    picked = members.last().cloned().map(|m| (m, None));
                }
            }
        }
        let model = picked.as_ref().map(|(m, _)| m.clone());
        let host = picked.as_ref().and_then(|(_, h)| h.clone());
        let wait_ms = model
            .as_deref()
            .map(|m| Self::wait_for_cfg(&cfg, m))
            .unwrap_or(0);
        let fallbacks: Vec<String> = cfg
            .tiers
            .get(&tier)
            .map(|ms| {
                ms.iter()
                    .filter(|m| model.as_deref() != Some(m.as_str()))
                    .filter(|m| !(cfg.local_only && cfg.cloud_models.contains(*m)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        // Issue #23: name every fallback candidate the client did not get,
        // with the cause it was skipped for — the preflight reason when it
        // was tried and failed, `no_context` when its window cannot hold
        // `need_tokens`.
        let mut fallbacks_skipped: Vec<String> = Vec::new();
        for m in &fallbacks {
            let cause = tried_skips
                .iter()
                .find(|(tm, _)| tm == m)
                .map(|(_, r)| r.clone())
                .or_else(|| {
                    (!model_fits(&cfg.contexts, m, need_tokens)).then(|| "no_context".to_string())
                });
            if let Some(cause) = cause {
                fallbacks_skipped.push(format!("fallback: {m} skipped ({cause})"));
            }
        }
        let conf_rounded = (confidence * 1000.0).round() / 1000.0;
        json!({
            "tier": tier,
            "reason": reason.unwrap_or_else(|| "classified".to_string()),
            "confidence": conf_rounded,
            "model": model,
            "host": host,
            "preflight": if model.is_some() { "ensure" } else { "unavailable" },
            "wait_ms": wait_ms,
            "fallbacks": fallbacks,
            "fallbacks_skipped": fallbacks_skipped,
        })
    }

    pub async fn health(&self) -> Value {
        let cfg = self.config.read().await.clone();
        let mut latencies = self.preflight_latencies.lock().unwrap().clone();
        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p50 = if latencies.is_empty() {
            0.0
        } else {
            latencies[latencies.len() / 2]
        };
        let p95 = if latencies.is_empty() {
            0.0
        } else {
            let idx = ((latencies.len() as f64) * 0.95) as usize;
            latencies[idx.min(latencies.len() - 1)]
        };
        let dec = self.decisioning_status().await;
        let classifier = if !cfg.decisioning_url.is_empty() && !cfg.decisioning_model.is_empty() {
            "up"
        } else {
            "heuristic"
        };
        let c = self.counters.lock().unwrap();
        json!({
            "status": "ok",
            "requests_total": c.requests_total,
            "auto_routed": c.auto_routed,
            "passthrough": c.passthrough,
            "preflight_ensure": c.preflight_ensure,
            "preflight_skip": c.preflight_skip,
            "fallbacks_used": c.fallbacks_used,
            "preflight_p50_ms": (p50 * 10.0).round() / 10.0,
            "preflight_p95_ms": (p95 * 10.0).round() / 10.0,
            "classifier": classifier,
            "decisioning": dec,
            "decisioning_state": dec,
            "local_only": cfg.local_only,
            "tiers": cfg.tier_order,
        })
    }
}

/// Issue #16: distinguishes a transient-busy 409 from the controller from a
/// permanent refusal. Busy refusals carry `status: "busy"`, an `error` string
/// starting with "busy" (oMLX solo-model / cannot-evict), or a non-empty
/// `busy_models` list. Permanent 409s (`insufficient memory`,
/// `no_controllable_placement`, `unavailable`, `host_memory_cap`) never clear
/// by waiting and must not be retried.
/// Issue #23: a refusal payload must carry a `reason` beside the error
/// string so clients never reconstruct why a request was refused. Derived
/// from `error.message` (object form) or the top-level `error` string;
/// an existing `reason` is never overwritten.
fn with_refusal_reason(mut payload: Value) -> Value {
    if payload.get("reason").and_then(|r| r.as_str()).is_some() {
        return payload;
    }
    let reason = match payload.get("error") {
        Some(Value::Object(err)) => err
            .get("message")
            .and_then(|m| m.as_str())
            .map(str::to_string),
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    if let Some(reason) = reason {
        payload["reason"] = json!(reason);
    }
    payload
}

fn ensure_refusal_is_busy(payload: &Value) -> bool {
    if payload.get("status").and_then(|v| v.as_str()) == Some("busy") {
        return true;
    }
    if payload
        .get("error")
        .and_then(|v| v.as_str())
        .is_some_and(|e| e.starts_with("busy"))
    {
        return true;
    }
    payload
        .get("busy_models")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
}

/// Ordered model candidates for a tier: the tier's own members first, then
/// heavier tiers. Under local-only, cloud members are never candidates and the
/// walk continues *down* the tier order so a cloud-only tier degrades to the
/// best local model instead of failing.
/// Build the `auto` decisioning prompt with criteria + live active tier->model inventory.
pub fn build_classifier_instruction(cfg: &RouterConfig) -> String {
    let mut lines: Vec<String> = cfg
        .criteria
        .iter()
        .map(|(tier, desc)| format!("- {tier}: {desc}"))
        .collect();
    lines.sort();
    let criteria_text = lines.join("\n");

    let mut inv_lines: Vec<String> = Vec::new();
    for tier in &cfg.tier_order {
        let Some(members) = cfg.tiers.get(tier) else {
            continue;
        };
        let active: Vec<String> = members
            .iter()
            .filter(|m| !(cfg.local_only && cfg.cloud_models.contains(*m)))
            .map(|m| {
                let is_cloud = cfg.cloud_models.contains(m);
                let is_free = cfg.free_models.contains(m);
                match (is_cloud, is_free) {
                    (true, true) => format!("{m} [cloud,free]"),
                    (true, false) => format!("{m} [cloud]"),
                    (false, true) => format!("{m} [free]"),
                    (false, false) => m.clone(),
                }
            })
            .collect();
        if !active.is_empty() {
            inv_lines.push(format!("- {tier}: {}", active.join(", ")));
        }
    }
    let mode_line = if cfg.local_only {
        "Mode: local-only (cloud disabled)"
    } else {
        "Mode: hybrid (local + cloud)"
    };
    let inventory_block = if inv_lines.is_empty() {
        String::new()
    } else {
        format!("\n{mode_line}\nActive cluster tiers:\n{}", inv_lines.join("\n"))
    };

    format!(
        "Classify the user request into exactly one tier. Pick the smallest tier that can handle it fully.\nEvaluate the FULL conversation context across all turns (not just a short confirmation like 'ok' or 'go ahead'). If the session involves coding, debugging, architecture, or multi-step reasoning, maintain that higher tier.\nCriteria:\n{criteria_text}{inventory_block}\nRespond with JSON only: {{\"tier\": \"<tier name>\", \"confidence\": <number 0..1>}}"
    )
}

pub fn tier_candidates(cfg: &RouterConfig, tier: &str, need_tokens: u64) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let idx = cfg.tier_order.iter().position(|t| t == tier).unwrap_or(0);

    fn push_members(
        cfg: &RouterConfig,
        out: &mut Vec<String>,
        tier: &str,
        need_tokens: u64,
    ) {
        if let Some(members) = cfg.tiers.get(tier) {
            // Two passes preserve declaration order while preferring local / free
            // candidates ahead of paid cloud models to conserve tokens/quota.
            let eligible: Vec<&String> = members
                .iter()
                .filter(|model| {
                    !(cfg.local_only && cfg.cloud_models.contains(*model))
                        && model_fits(&cfg.contexts, model, need_tokens)
                })
                .collect();
            for model in eligible
                .iter()
                .filter(|m| !cfg.cloud_models.contains(**m) || cfg.free_models.contains(**m))
                .chain(
                    eligible
                        .iter()
                        .filter(|m| cfg.cloud_models.contains(**m) && !cfg.free_models.contains(**m)),
                )
            {
                if !out.contains(*model) {
                    out.push((*model).clone());
                }
            }
        }
    }

    for t in cfg.tier_order.iter().skip(idx) {
        push_members(cfg, &mut out, t, need_tokens);
    }
    if cfg.local_only {
        for t in cfg.tier_order.iter().take(idx).rev() {
            push_members(cfg, &mut out, t, need_tokens);
        }
    }
    out
}

/// Coarse token estimate used only for routing/refusal decisions (~4 chars per
/// token plus per-message overhead). Good enough to keep a 100k-token prompt
/// away from a 32k model.
pub fn estimate_tokens(text: &str) -> u64 {
    ((text.chars().count() as u64).saturating_add(3)) / 4 + 16
}

/// Issue #79: token estimate for a whole conversation — the sum of
/// `message_text` over every message, joined with newlines. Shared by
/// `/route` (route_payload) and the context guard in handle_model_request
/// so the dry-run and the forwarded request always agree on `need_tokens`.
pub fn conversation_need_tokens(msgs: &[Value]) -> u64 {
    estimate_tokens(
        &msgs
            .iter()
            .map(|m| message_text(m.get("content")))
            .collect::<Vec<String>>()
            .join("\n"),
    )
}

/// A model with an unknown context window is never rejected on size.
pub fn model_fits(contexts: &HashMap<String, u64>, model: &str, need: u64) -> bool {
    contexts.get(model).map(|ctx| *ctx >= need).unwrap_or(true)
}

pub fn extract_last_user(messages: &[Value]) -> String {    for m in messages.iter().rev() {
        if m.get("role").and_then(|v| v.as_str()) == Some("user") {
            return message_text(m.get("content"));
        }
    }
    String::new()
}

/// Text of one message's content, flattened from multimodal parts. Never panics;
/// non-text parts (images, tool blobs) are skipped.
fn message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<&str>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Issue #40: the classifier sees the conversation, not just the last prompt:
/// system (truncated) + first user turn + last assistant turn + last user turn,
/// capped at ~2k tokens (~8k chars). Text-only; empty for empty input.
/// Issue #40: the auto path classifies on the bounded transcript when messages
/// are present, falling back to the last user message for prompt-only callers.
fn classify_prompt(messages: &[Value]) -> String {
    if messages.is_empty() {
        return String::new();
    }
    build_classify_context(messages)
}

/// Issue #40: floors that only ever raise a tier. Agentic floor: a
/// tools-bearing request never runs below `agentic_floor` (default "normal").
/// Context floor: payloads above `context_floor_tokens` (default 24k tokens)
/// get at least the agentic floor tier.
fn apply_floors(
    cfg: &RouterConfig,
    need_tokens: usize,
    has_tools: bool,
    tier: String,
) -> (String, Option<&'static str>) {
    if matches!(cfg.agentic_floor.as_deref(), Some("off" | "none")) {
        return (tier, None);
    }
    let floor_tier = cfg
        .agentic_floor
        .as_deref()
        .filter(|t| cfg.tier_order.iter().any(|x| x == t))
        .unwrap_or("normal")
        .to_string();
    let floor_rank = tier_rank(cfg, &floor_tier);
    let current_rank = tier_rank(cfg, &tier);

    if has_tools && current_rank < floor_rank {
        return (floor_tier, Some("tools floor"));
    }
    if need_tokens > cfg.context_floor_tokens as usize && current_rank < floor_rank {
        return (floor_tier, Some("context floor"));
    }
    (tier, None)
}

fn now_hhmm() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let local = secs + (chrono::Local::now().offset().local_minus_utc() as u64);
    format!("{:02}:{:02}", (local / 3600) % 24, (local % 3600) / 60)
}

/// Lower index = lighter tier (tier_order is light→heavy).
fn tier_rank(cfg: &RouterConfig, tier: &str) -> usize {
    cfg.tier_order.iter().position(|t| t == tier).unwrap_or(usize::MAX)
}

fn msg_role(m: &Value) -> Option<&str> {
    m.get("role").and_then(|v| v.as_str())
}

/// Issue #40: continuation/confirmation nudges reuse the conversation's tier
/// instead of reclassifying ("continue", "ok", "okay", "go ahead", "lgtm", ...).
pub fn is_stub_message(s: &str) -> bool {
    const STUBS: &[&str] = &[
        "continue",
        "go on",
        "go ahead",
        "go",
        "proceed",
        "yes",
        "yes please",
        "yep",
        "yeah",
        "yup",
        "ok",
        "okay",
        "k",
        "ok do it",
        "ok go ahead",
        "okay go ahead",
        "sure",
        "do it",
        "do that",
        "next",
        "sounds good",
        "looks good",
        "lgtm",
        "ship it",
        "apply it",
        "make it so",
        "keep going",
        "try again",
        "carry on",
        "approved",
        "confirmed",
        "please continue",
    ];
    let norm = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['.', '!', ',', '?'])
        .trim()
        .to_lowercase();
    STUBS.contains(&norm.as_str())
}

fn affinity_session_key(headers: &HeaderMap, messages: &[Value]) -> Option<String> {
    for name in ["x-cuttle-session", "x-session-id"] {
        if let Some(val) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!("hdr:{val}"));
        }
    }
    if messages.is_empty() {
        return None;
    }
    Some(session_prompt_key(messages).unwrap_or_else(|| sticky_key(messages)))
}

/// Issue #40: conversation identity = hash(system + first user text). Stable
/// across appended turns; hex of the first 16 sha256 bytes.
pub fn sticky_key(messages: &[Value]) -> String {
    let mut basis = String::new();
    if let Some(sys) = messages.iter().find(|m| msg_role(m) == Some("system")) {
        basis.push_str(&message_text(sys.get("content")));
        basis.push('\n');
    }
    if let Some(first) = messages.iter().find(|m| msg_role(m) == Some("user")) {
        basis.push_str(&message_text(first.get("content")));
    }
    let mut hasher = Sha256::new();
    hasher.update(basis.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..16])
}

/// Issue #40: classification outcome with the human-readable reason the
/// decision log records (`sticky`, `classified`, floors).
#[derive(Debug, Clone)]
pub struct ClassifyHit {
    pub tier: String,
    pub reason: String,
}

/// Secondary sticky key anchored purely on the first substantive user prompt
/// (>= 24 chars), so sessions resumed after dynamic system-prompt mutations
/// (timestamps, git status, reminders) still recover their tier.
pub fn session_prompt_key(messages: &[Value]) -> Option<String> {
    let first_user = messages
        .iter()
        .find(|m| msg_role(m) == Some("user"))
        .map(|m| message_text(m.get("content")))?;
    let trimmed = first_user.trim();
    if trimmed.chars().count() < 24 || is_stub_message(trimmed) {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"first-user:");
    hasher.update(trimmed.as_bytes());
    let digest = hasher.finalize();
    Some(hex::encode(&digest[..16]))
}

pub fn resolve_sticky_path() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("CUTTLE_STICKY_PATH") {
        let trimmed = v.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    dirs::home_dir().map(|h| h.join(".cuttle").join("sticky_tiers.json"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedStickyEntry {
    tier: String,
    hhmm: String,
    updated_epoch_s: u64,
}

#[derive(Debug, Clone)]
struct StickyEntry {
    tier: String,
    at: Instant,
    hhmm: String,
    updated_epoch_s: u64,
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Issue #40 / #55: sticky tier store with optional disk persistence across restarts.
/// Entries expire after `ttl` from last use and are LRU-bounded.
#[derive(Debug)]
pub struct StickyTiers {
    entries: std::sync::Mutex<HashMap<String, StickyEntry>>,
    order: std::sync::Mutex<Vec<String>>,
    ttl: Duration,
    max: usize,
    persist_path: Option<PathBuf>,
}

impl StickyTiers {
    pub fn with_ttl(ttl: Duration, max: usize) -> Self {
        Self::with_persistence(ttl, max, None)
    }

    pub fn with_persistence(ttl: Duration, max: usize, persist_path: Option<PathBuf>) -> Self {
        let mut loaded_entries: HashMap<String, StickyEntry> = HashMap::new();
        let mut loaded_order: Vec<String> = Vec::new();
        let now_ep = now_epoch_s();
        if let Some(ref p) = persist_path {
            if let Ok(raw) = std::fs::read_to_string(p) {
                if let Ok(map) =
                    serde_json::from_str::<HashMap<String, PersistedStickyEntry>>(&raw)
                {
                    let mut pairs: Vec<(String, PersistedStickyEntry)> = map
                        .into_iter()
                        .filter(|(_, e)| now_ep.saturating_sub(e.updated_epoch_s) < ttl.as_secs())
                        .collect();
                    pairs.sort_by_key(|(_, e)| e.updated_epoch_s);
                    let max_cap = max.max(1);
                    if pairs.len() > max_cap {
                        pairs = pairs.split_off(pairs.len() - max_cap);
                    }
                    let now_inst = Instant::now();
                    for (k, e) in pairs {
                        let age_s = now_ep.saturating_sub(e.updated_epoch_s);
                        let at = now_inst
                            .checked_sub(Duration::from_secs(age_s))
                            .unwrap_or(now_inst);
                        loaded_order.push(k.clone());
                        loaded_entries.insert(
                            k,
                            StickyEntry {
                                tier: e.tier,
                                at,
                                hhmm: e.hhmm,
                                updated_epoch_s: e.updated_epoch_s,
                            },
                        );
                    }
                }
            }
        }
        Self {
            entries: Mutex::new(loaded_entries),
            order: Mutex::new(loaded_order),
            ttl,
            max: max.max(1),
            persist_path,
        }
    }

    pub fn get(&self, key: &str) -> Option<(String, String)> {
        let found = {
            let entries = self.entries.lock().unwrap();
            match entries.get(key) {
                Some(entry) if entry.at.elapsed() < self.ttl => {
                    Some((entry.tier.clone(), entry.hhmm.clone()))
                }
                _ => None,
            }
        };
        let (tier, hhmm) = found?;
        let mut order = self.order.lock().unwrap();
        if let Some(pos) = order.iter().position(|k| k == key) {
            order.remove(pos);
        }
        order.push(key.to_string());
        Some((tier, hhmm))
    }

    pub fn set(&self, key: String, tier: String) {
        let hhmm = now_hhmm();
        let updated_epoch_s = now_epoch_s();
        {
            let mut entries = self.entries.lock().unwrap();
            entries.insert(
                key.clone(),
                StickyEntry {
                    tier,
                    at: Instant::now(),
                    hhmm,
                    updated_epoch_s,
                },
            );
        }
        {
            let mut order = self.order.lock().unwrap();
            if let Some(pos) = order.iter().position(|k| *k == key) {
                order.remove(pos);
            }
            order.push(key);
            while order.len() > self.max {
                if let Some(evict) = order.first().cloned() {
                    order.remove(0);
                    let mut entries = self.entries.lock().unwrap();
                    entries.remove(&evict);
                }
            }
        }
        self.flush_to_disk();
    }

    pub fn prune_expired(&self) {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, e| e.at.elapsed() < self.ttl);
        let mut order = self.order.lock().unwrap();
        order.retain(|k| entries.contains_key(k));
    }

    /// Drop every sticky tier, including the on-disk copy, so a later process
    /// start cannot restore a tier from a routing generation that is gone.
    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
        self.order.lock().unwrap().clear();
        self.flush_to_disk();
    }

    fn flush_to_disk(&self) {
        let Some(ref path) = self.persist_path else {
            return;
        };
        let snapshot: HashMap<String, PersistedStickyEntry> = {
            let entries = self.entries.lock().unwrap();
            entries
                .iter()
                .filter(|(_, e)| e.at.elapsed() < self.ttl)
                .map(|(k, e)| {
                    (
                        k.clone(),
                        PersistedStickyEntry {
                            tier: e.tier.clone(),
                            hhmm: e.hhmm.clone(),
                            updated_epoch_s: e.updated_epoch_s,
                        },
                    )
                })
                .collect()
        };
        if let Ok(json_bytes) = serde_json::to_vec(&snapshot) {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // Issue #81: unique-tmp atomic write via telemetry::write_atomic —
            // a fixed "json.tmp" name lets two concurrent flushes interleave.
            let _ = crate::router::telemetry::write_atomic(path, &json_bytes);
        }
    }
}

/// Build full multi-turn session context for live classification:
/// system head (capped so system prompts cannot crowd out user turns) +
/// first user + recent substantive user turns + last assistant + last user.
pub fn build_session_classify_context(messages: &[Value]) -> String {
    const SYS_CAP: usize = 900;
    const TURN_CAP: usize = 1_100;
    const TOTAL_CAP: usize = 6_000;

    let mut sections: Vec<String> = Vec::new();
    let clip = |s: &str, max_chars: usize| -> String {
        let t = s.trim();
        if t.chars().count() <= max_chars {
            t.to_string()
        } else {
            let mut clipped: String = t.chars().take(max_chars).collect();
            clipped.push('…');
            clipped
        }
    };

    if let Some(sys) = messages.iter().find(|m| msg_role(m) == Some("system")) {
        let text = message_text(sys.get("content"));
        if !text.trim().is_empty() {
            sections.push(format!("[system]: {}", clip(&text, SYS_CAP)));
        }
    }

    // Collect non-system turns with indices so we keep chronological order without duplicates.
    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| msg_role(m) == Some("user"))
        .map(|(i, _)| i)
        .collect();
    let first_user_idx = user_indices.first().copied();
    let last_user_idx = user_indices.last().copied();
    let last_asst_idx = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| msg_role(m) == Some("assistant"))
        .map(|(i, _)| i);

    let mut chosen: Vec<(usize, &'static str, String)> = Vec::new();
    if let Some(idx) = first_user_idx {
        let txt = message_text(messages[idx].get("content"));
        if !txt.trim().is_empty() {
            chosen.push((idx, "first user", clip(&txt, TURN_CAP)));
        }
    }

    // Include up to 3 most recent substantive intermediate user turns so mid-session
    // complex requests aren't hidden when last user is a short follow-up like "ok".
    let mid_users: Vec<usize> = user_indices
        .iter()
        .copied()
        .filter(|&i| Some(i) != first_user_idx && Some(i) != last_user_idx)
        .filter(|&i| !is_stub_message(&message_text(messages[i].get("content"))))
        .collect();
    for idx in mid_users.into_iter().rev().take(3).rev() {
        let txt = message_text(messages[idx].get("content"));
        if !txt.trim().is_empty() {
            chosen.push((idx, "earlier user", clip(&txt, TURN_CAP)));
        }
    }

    if let Some(idx) = last_asst_idx {
        let txt = message_text(messages[idx].get("content"));
        if !txt.trim().is_empty() {
            chosen.push((idx, "last assistant", clip(&txt, TURN_CAP)));
        }
    }

    if let Some(idx) = last_user_idx {
        if Some(idx) != first_user_idx {
            let txt = message_text(messages[idx].get("content"));
            if !txt.trim().is_empty() {
                chosen.push((idx, "last user", clip(&txt, TURN_CAP)));
            }
        }
    }

    chosen.sort_by_key(|(idx, _, _)| *idx);
    for (_, label, txt) in chosen {
        sections.push(format!("[{label}]: {txt}"));
    }

    let joined = sections.join("\n");
    if joined.chars().count() <= TOTAL_CAP {
        joined
    } else {
        joined.chars().take(TOTAL_CAP).collect()
    }
}

pub fn build_classify_context(messages: &[Value]) -> String {
    const MAX_CHARS: usize = 8_000;
    let mut parts: Vec<(String, String)> = Vec::new();

    if let Some(sys) = messages.iter().find(|m| msg_role(m) == Some("system")) {
        let text = message_text(sys.get("content"));
        let head: String = text.chars().take(MAX_CHARS / 4).collect();
        parts.push(("system".into(), head));
    }
    if let Some(first) = messages.iter().find(|m| msg_role(m) == Some("user")) {
        parts.push(("first user".into(), message_text(first.get("content"))));
    }
    if let Some(last_asst) = messages.iter().rev().find(|m| msg_role(m) == Some("assistant")) {
        parts.push(("last assistant".into(), message_text(last_asst.get("content"))));
    }
    if let Some(last_user) = messages.iter().rev().find(|m| msg_role(m) == Some("user")) {
        parts.push(("last user".into(), message_text(last_user.get("content"))));
    }

    let mut out = String::new();
    for (_label, text) in parts {
        if text.trim().is_empty() {
            continue;
        }
        if out.chars().count() + text.chars().count() > MAX_CHARS {
            let room = MAX_CHARS.saturating_sub(out.chars().count());
            out.push_str(&text.chars().take(room).collect::<String>());
            break;
        }
        out.push('\n');
        out.push_str(&text);
    }
    out
}

#[derive(Clone)]
struct AppState {
    router: Arc<RouterService>,
    site_path: Option<PathBuf>,
}

async fn handle_route(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let tier_hdr = {
        let header_name = st.router.config.read().await.tier_header.clone();
        headers
            .get(header_name.as_str())
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let res = st.router.route_payload(&body, tier_hdr.as_deref()).await;
    (StatusCode::OK, Json(res))
}

async fn handle_healthz(State(st): State<AppState>) -> impl IntoResponse {
    (StatusCode::OK, Json(st.router.health().await))
}

async fn handle_telemetry(State(st): State<AppState>) -> impl IntoResponse {
    (StatusCode::OK, Json(st.router.telemetry.snapshot()))
}

async fn handle_schedule(State(st): State<AppState>) -> impl IntoResponse {
    let measured = st.router.telemetry.measured_tps_map();
    let wedged = st.router.telemetry.wedged_set();
    (
        StatusCode::OK,
        Json(st.router.scheduler.debug_snapshot(&measured, &wedged)),
    )
}

async fn handle_reload(State(st): State<AppState>) -> impl IntoResponse {
    let Some(site_path) = &st.site_path else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "router started without --site" })),
        );
    };
    let site = match load_and_validate(site_path) {
        Ok(s) => s,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": e.0 }))),
    };
    st.router.apply_config(routing_config(&site)).await;
    let tiers = st.router.config.read().await.tier_order.clone();
    (StatusCode::OK, Json(json!({ "ok": true, "tiers": tiers })))
}

/// Issue #89: context for watching a forwarded request's upstream response
/// for litellm slot-exhaustion errors (429 "all max_parallel_requests slots
/// in use") so wedged placements surface in `/telemetry`.
struct SlotWatch {
    model: String,
    node: String,
    telemetry: Arc<TelemetryStore>,
}

/// Context for a model-routed forward. `requested_model` canonicalizes any
/// deployment alias litellm echoes back (issue #33); `router` is the
/// decision-log target for `forward_failed` records (issue #39).
struct ForwardCtx<'a> {
    requested_model: &'a str,
    router: &'a RouterService,
}

/// Issue #33: litellm echoes the deployment alias (e.g. `qwen4-35b@framework`)
/// in response `model` fields. The client-facing name is the canonical
/// requested model with any `@host` suffix stripped, so strip the alias off
/// the echoed value. When the echoed field carries no '@' the value passes
/// through unchanged — the common path does no rewriting.
fn canonical_model_name(requested: &str, echoed: &str) -> String {
    if !echoed.contains('@') {
        return echoed.to_string();
    }
    let canonical = match requested.rfind('@') {
        Some(i) => &requested[..i],
        None => requested,
    };
    if canonical.is_empty() {
        // Degenerate empty requested name: fall back to the echoed base.
        match echoed.rfind('@') {
            Some(i) => echoed[..i].to_string(),
            None => echoed.to_string(),
        }
    } else {
        canonical.to_string()
    }
}

/// Issue #33: rewrite a buffered JSON response body's `model` field to the
/// canonical requested name. Returns `None` — pass the bytes through
/// unchanged — when the body is not JSON, has no string `model` field, or
/// the field carries no '@' alias.
fn rewrite_model_alias(bytes: &[u8], requested_model: &str) -> Option<Vec<u8>> {
    let mut parsed: Value = serde_json::from_slice(bytes).ok()?;
    let echoed = parsed.get("model")?.as_str()?;
    if !echoed.contains('@') {
        return None;
    }
    parsed["model"] = json!(canonical_model_name(requested_model, echoed));
    serde_json::to_vec(&parsed).ok()
}

/// Issue #33: per-SSE-line alias rewrite for `data:` chunks. Only a line
/// that starts with `data:`, parses as a JSON object whose `model` field
/// contains '@' is touched; everything else (including `data: [DONE]`) is
/// returned byte-identical.
fn rewrite_sse_line(line: &[u8], requested_model: &str) -> Vec<u8> {
    let Some(rest) = line.strip_prefix(b"data:") else {
        return line.to_vec();
    };
    let payload = rest.trim_ascii();
    if !payload.starts_with(b"{") || !payload.contains(&b'@') {
        return line.to_vec();
    }
    let Ok(mut parsed) = serde_json::from_slice::<Value>(payload) else {
        return line.to_vec();
    };
    let Some(echoed) = parsed.get("model").and_then(|v| v.as_str()) else {
        return line.to_vec();
    };
    if !echoed.contains('@') {
        return line.to_vec();
    }
    parsed["model"] = json!(canonical_model_name(requested_model, echoed));
    match serde_json::to_vec(&parsed) {
        Ok(rewritten) => [b"data: ".to_vec(), rewritten].concat(),
        Err(_) => line.to_vec(),
    }
}

fn inject_cuttle_metadata(
    body: &mut Value,
    upstream_path: &str,
    host: &str,
    backend: Option<&str>,
) {
    if upstream_path == "/v1/messages" || host.is_empty() {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let meta = obj
        .entry("metadata")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Some(meta_obj) = meta.as_object_mut() {
        meta_obj.insert("cuttle_host".into(), json!(host));
        if let Some(b) = backend.filter(|b| !b.is_empty()) {
            meta_obj.insert("cuttle_backend".into(), json!(b));
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_upstream(
    upstream_path: &str,
    req_headers: &HeaderMap,
    body: &Value,
    router: &RouterService,
    extra_headers: Option<&[(&str, &str)]>,
    tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    lease: Option<LeaseGuard>,
) -> Response {
    let url = format!("{}{}", router.litellm_url, upstream_path);
    let mut req = router
        .proxy_client
        .post(&url)
        .header("Content-Type", "application/json");
    for h in [
        "authorization",
        "x-api-key",
        "anthropic-version",
        "anthropic-beta",
        "accept",
    ] {
        if let Some(val) = req_headers.get(h).and_then(|v| v.to_str().ok()) {
            req = req.header(h, val);
        }
    }
    if let Some(extras) = extra_headers {
        for (k, v) in extras {
            req = req.header(*k, *v);
        }
    }
    // Issue #33/#39: carry the client's requested model name (the body's
    // value, which may hold a `@host` pin) for alias canonicalization, and
    // the router for `forward_failed` records when the send fails.
    let requested_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let fwd = ForwardCtx {
        requested_model: &requested_model,
        router,
    };
    stream_upstream_response(
        req.json(body).send().await,
        extra_headers,
        tracker,
        slot_watch,
        Some(fwd),
        lease,
    )
    .await
}

const SLOT_EXHAUSTED_MARKER: &str = "max_parallel_requests slots";
const SLOT_EXHAUSTED_PEEK_LIMIT: usize = 64 * 1024;

async fn stream_upstream_response(
    upstream_res: Result<reqwest::Response, reqwest::Error>,
    extra_headers: Option<&[(&str, &str)]>,
    mut tracker: Option<StreamTracker>,
    slot_watch: Option<&SlotWatch>,
    fwd: Option<ForwardCtx<'_>>,
    lease: Option<LeaseGuard>,
) -> Response {
    let mut upstream = match upstream_res {
        Ok(r) => r,
        Err(e) => {
            if let Some(t) = tracker.take() {
                t.finish(StatusCode::BAD_GATEWAY.as_u16());
            }
            // Issue #39: the forward never reached litellm; record it in the
            // decision log before answering 502.
            if let Some(fwd) = &fwd {
                fwd.router.log_forward_failure(
                    fwd.requested_model,
                    "upstream_connect",
                    &format!("{e}"),
                );
            }
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": { "message": format!("upstream error: {e}") } })),
            )
                .into_response();
        }
    };
    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    // Issue #26: a cloud 402 is quota trouble on every response path; record
    // it before any body handling. The 429 case is classified below, after
    // the litellm slot-exhaustion check (a wedged gateway is not a quota
    // death).
    if status == StatusCode::PAYMENT_REQUIRED {
        if let Some(fwd) = &fwd {
            fwd.router
                .note_upstream_quota(fwd.requested_model, status.as_u16())
                .await;
        }
    }
    let is_sse = upstream
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
    if let Some(t) = tracker.as_mut() {
        t.set_sse(is_sse);
    }
    // Issue #89: litellm signals a wedged deployment with 429 plus a
    // slot-exhaustion error body. Buffer that small JSON error, record the
    // event, and pass the body through unchanged; other responses stream
    // through as before.
    if status == StatusCode::TOO_MANY_REQUESTS && !is_sse {
        let mut buf = Vec::new();
        let mut capped = false;
        while let Some(chunk) = upstream.chunk().await.unwrap_or(None) {
            buf.extend_from_slice(&chunk);
            if buf.len() > SLOT_EXHAUSTED_PEEK_LIMIT {
                capped = true;
                break;
            }
        }
        let hit = !capped
            && buf
                .windows(SLOT_EXHAUSTED_MARKER.len())
                .any(|w| w.eq_ignore_ascii_case(SLOT_EXHAUSTED_MARKER.as_bytes()));
        if hit {
            if let Some(watch) = slot_watch {
                watch
                    .telemetry
                    .record_slot_exhausted(&watch.model, &watch.node);
            }
        } else if let Some(fwd) = &fwd {
            // Issue #26: a 429 without the slot-exhaustion marker is a real
            // upstream rate limit — a quota event for cloud models only.
            fwd.router
                .note_upstream_quota(fwd.requested_model, status.as_u16())
                .await;
        }
        let mut resp = Response::new(Body::from(buf));
        *resp.status_mut() = status;
        for (k, v) in upstream.headers() {
            let lower = k.as_str().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "transfer-encoding" | "content-encoding" | "content-length"
            ) {
                continue;
            }
            resp.headers_mut().append(k.clone(), v.clone());
        }
        if let Some(extras) = extra_headers {
            for (k, v) in extras {
                if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                    resp.headers_mut().insert(hn, hv);
                }
            }
        }
        return resp;
    }
    // Issue #33: buffer the non-streaming response so a deployment alias
    // echoed in the `model` field can be rewritten to the canonical
    // requested name. Content-Length is recomputed from the new bytes;
    // bodies without an alias pass through unchanged.
    if !is_sse {
        if let Some(fwd) = &fwd {
            let mut buf = Vec::new();
            while let Some(chunk) = upstream.chunk().await.unwrap_or(None) {
                buf.extend_from_slice(&chunk);
            }
            if let Some(t) = tracker.take() {
                t.finish(status.as_u16());
            }
            let rewritten = rewrite_model_alias(&buf, fwd.requested_model);
            let body_len = rewritten.as_ref().map_or(buf.len(), |b| b.len());
            let mut resp = Response::new(match rewritten {
                Some(bytes) => Body::from(bytes),
                None => Body::from(buf),
            });
            *resp.status_mut() = status;
            for (k, v) in upstream.headers() {
                let lower = k.as_str().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "transfer-encoding" | "content-encoding" | "content-length"
                ) {
                    continue;
                }
                resp.headers_mut().append(k.clone(), v.clone());
            }
            if let Some(extras) = extra_headers {
                for (k, v) in extras {
                    if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                        resp.headers_mut().insert(hn, hv);
                    }
                }
            }
            resp.headers_mut().insert(
                HeaderName::from_static("content-length"),
                HeaderValue::from(body_len),
            );
            return resp;
        }
    }
    let mut resp_headers = HeaderMap::new();
    for (k, v) in upstream.headers() {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "transfer-encoding" | "content-encoding" | "content-length"
        ) {
            continue;
        }
        resp_headers.append(k.clone(), v.clone());
    }
    if let Some(extras) = extra_headers {
        for (k, v) in extras {
            if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                resp_headers.insert(hn, hv);
            }
        }
    }
    let status_u16 = status.as_u16();
    // Issue #33: when a canonical name is known, SSE chunks are re-framed on
    // newline boundaries so a `model` alias split across chunks still gets
    // rewritten; the carry buffer stays empty (zero work) without one.
    let requested_model = fwd.as_ref().map(|f| f.requested_model.to_string());
    let stream = futures_util::stream::unfold(
        (
            upstream.bytes_stream(),
            tracker,
            status_u16,
            Vec::new(),
            requested_model,
            lease,
        ),
        |(mut inner, mut trk, st, mut carry, model, lease)| async move {
            match inner.next().await {
                Some(Ok(bytes)) => {
                    if let Some(t) = trk.as_mut() {
                        t.on_chunk(&bytes);
                    }
                    let out = match model.as_deref() {
                        None => bytes,
                        Some(m) => {
                            carry.extend_from_slice(&bytes);
                            let mut out = Vec::new();
                            let mut start = 0usize;
                            for (i, b) in carry.iter().enumerate() {
                                if *b == b'\n' {
                                    out.extend_from_slice(&rewrite_sse_line(&carry[start..i], m));
                                    out.push(b'\n');
                                    start = i + 1;
                                }
                            }
                            carry.drain(..start);
                            Bytes::from(out)
                        }
                    };
                    Some((Ok::<_, std::io::Error>(out), (inner, trk, st, carry, model, lease)))
                }
                Some(Err(e)) => {
                    if let Some(t) = trk.take() {
                        t.finish(StatusCode::BAD_GATEWAY.as_u16());
                    }
                    Some((Err(std::io::Error::other(e)), (inner, None, st, carry, model, lease)))
                }
                None => {
                    if let Some(t) = trk.take() {
                        t.finish(st);
                    }
                    // Flush a trailing partial line (no final newline).
                    if !carry.is_empty() {
                        let tail = std::mem::take(&mut carry);
                        let line = match model.as_deref() {
                            Some(m) => rewrite_sse_line(&tail, m),
                            None => tail,
                        };
                        return Some((Ok::<_, std::io::Error>(Bytes::from(line)), (inner, trk, st, carry, model, lease)));
                    }
                    None
                }
            }
        },
    );
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = status;
    *resp.headers_mut() = resp_headers;
    resp
}

pub fn extract_responses_prompt(body: &Value) -> String {
    match body.get("input") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            for item in items.iter().rev() {
                if let Some(s) = item.as_str() {
                    return s.to_string();
                }
                if item.get("role").and_then(|v| v.as_str()) == Some("user") {
                    match item.get("content") {
                        Some(Value::String(s)) => return s.clone(),
                        Some(Value::Array(arr)) => {
                            let parts: Vec<&str> = arr
                                .iter()
                                .filter(|b| {
                                    matches!(
                                        b.get("type").and_then(|v| v.as_str()),
                                        Some("text" | "input_text")
                                    )
                                })
                                .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
                                .collect();
                            return parts.join(" ");
                        }
                        _ => {}
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

async fn handle_model_request(
    st: AppState,
    headers: HeaderMap,
    mut body: Value,
    upstream_path: &str,
    prompt: String,
) -> Response {
    st.router.counters.lock().unwrap().requests_total += 1;
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Issue #79: the context guard measures the whole conversation payload
    // (the same sum `/route` reports) — not the bounded classification
    // transcript (capped, would under-count) and not just the last user turn
    // (a 200k-token transcript ending in "ok" is still a 200k-token request).
    let empty_msgs: Vec<Value> = Vec::new();
    let body_msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_msgs);
    let need_tokens = if body_msgs.is_empty() {
        estimate_tokens(&prompt)
    } else {
        conversation_need_tokens(body_msgs)
    };

    let pool_header = headers
        .get("x-cuttle-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let pool_name = model
        .strip_prefix("pool/")
        .map(ToString::to_string)
        .or(pool_header);
    if let Some(pool) = pool_name {
        let exclude_families: Vec<String> = headers
            .get("x-cuttle-exclude-family")
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let aff_key = affinity_session_key(&headers, body_msgs);
        let measured = st.router.telemetry.measured_tps_map();
        let wedged = st.router.telemetry.wedged_set();
        let sched_req = ScheduleRequest {
            pool: pool.clone(),
            session_key: aff_key.clone(),
            need_tokens,
            exclude_families,
        };
        let Some((decision, lease_guard)) =
            st.router.scheduler.acquire_lease(&sched_req, &measured, &wedged)
        else {
            st.router.log_forward_failure(
                &model,
                "pool_unavailable",
                &format!("no eligible placement in pool '{pool}' for ~{need_tokens} tokens"),
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": {
                        "message": format!("no eligible placement in pool '{pool}'"),
                        "type": "pool_unavailable",
                        "pool": pool,
                    }
                })),
            )
                .into_response();
        };
        if !decision.loaded {
            let cfg = st.router.config.read().await.clone();
            if let Err(refusal) = st
                .router
                .guard_explicit(&cfg, &decision.model, Some(&decision.host))
                .await
            {
                drop(lease_guard);
                return refusal;
            }
        }
        let forwarded = {
            let cfg = st.router.config.read().await;
            RouterService::pinned_name(&cfg, &decision.model, Some(&decision.host))
        };
        if let Some(obj) = body.as_object_mut() {
            obj.insert("model".into(), json!(forwarded));
        }
        let watch = SlotWatch {
            model: decision.model.clone(),
            node: decision.host.clone(),
            telemetry: Arc::clone(&st.router.telemetry),
        };
        let tracker = Some(st.router.telemetry.begin_stream(
            decision.model.clone(),
            decision.host.clone(),
            None,
        ));
        let etc_str = decision.etc_ms.to_string();
        let resp_headers = [
            ("x-served-model", decision.model.as_str()),
            ("x-cuttle-host", decision.host.as_str()),
            ("x-cuttle-backend", decision.backend.as_str()),
            ("x-cuttle-pool", decision.pool.as_str()),
            ("x-cuttle-etc-ms", etc_str.as_str()),
        ];
        inject_cuttle_metadata(
            &mut body,
            upstream_path,
            &decision.host,
            Some(&decision.backend),
        );
        if upstream_path != "/v1/messages" {
            if let Some(meta_obj) = body.get_mut("metadata").and_then(|v| v.as_object_mut()) {
                meta_obj.insert("cuttle_pool".into(), json!(decision.pool));
                meta_obj.insert("cuttle_model".into(), json!(decision.model));
                meta_obj.insert("cuttle_etc_ms".into(), json!(decision.etc_ms));
            }
        }
        return forward_upstream(
            upstream_path,
            &headers,
            &body,
            &st.router,
            Some(&resp_headers),
            tracker,
            Some(&watch),
            Some(lease_guard),
        )
        .await;
    }

    if model != "auto" {
        {
            let cfg = st.router.config.read().await;
            if cfg.local_only && cfg.cloud_models.contains(&model) {
                // Issue #39: pre-forward guard refusal — record before answering.
                st.router.log_forward_failure(
                    &model,
                    "guard_refusal",
                    &format!("local-only mode is on; {model} is a cloud model"),
                );
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": format!(
                                "local-only mode is on: {model} is a cloud model and no cloud endpoint is configured; use a local model or `cuttle local off`"
                            ),
                            "type": "local_only",
                            "model": model,
                        }
                    })),
                )
                    .into_response();
            }
            if let Some(context) = cfg.contexts.get(&model) {
                if need_tokens > *context {
                    let fits = st.router.models_that_fit(&cfg, need_tokens);
                    let advice = if fits.is_empty() {
                        "no configured model can hold this prompt; raise a model's context or shorten it"
                            .to_string()
                    } else {
                        format!("use {}", fits.join(", "))
                    };
                    // Issue #39: pre-forward guard refusal — record before answering.
                    st.router.log_forward_failure(
                        &model,
                        "guard_refusal",
                        &format!("prompt is ~{need_tokens} tokens but {model} has a {context}-token context window"),
                    );
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": {
                                "message": format!(
                                    "prompt is ~{need_tokens} tokens but {model} has a {context}-token context window; {advice}"
                                ),
                                "type": "context_length_error",
                                "model": model,
                                "needed_tokens": need_tokens,
                                "context_window": context,
                            }
                        })),
                    )
                        .into_response();
                }
            }
        }
        let aff_key = affinity_session_key(&headers, body_msgs);
        let pref_host = aff_key
            .as_deref()
            .and_then(|k| st.router.preferred_host(k, &model));
        let model_lock = st.router.ensure_lock(&model);
        let ensure_guard = model_lock.lock().await;
        let (pinned, actual_host, actual_backend) = {
            // Clone and drop the config guard before awaiting the controller:
            // the guard may sleep through busy-retry budget (issue #16) and
            // must not hold the lock across that wait (issue #82).
            let cfg = st.router.config.read().await.clone();
            match st
                .router
                .guard_explicit(&cfg, &model, pref_host.as_deref())
                .await
            {
                Ok(outcome) => {
                    if let (Some(k), Some(h)) = (aff_key.as_deref(), outcome.host.as_deref()) {
                        st.router.remember_host(k, &model, h);
                    }
                    let pinned =
                        RouterService::pinned_name(&cfg, &model, outcome.host.as_deref());
                    ((pinned != model).then_some(pinned), outcome.host, outcome.backend)
                }
                Err(refusal) => {
                    st.router.counters.lock().unwrap().guard_refusals += 1;
                    // Issue #39: the controller /ensure guard refused; record
                    // before answering with the refusal.
                    st.router.log_forward_failure(
                        &model,
                        "guard_refusal",
                        "controller /ensure guard refused the request",
                    );
                    return refusal;
                }
            }
        };
        if let Some(pinned) = pinned {
            if let Some(obj) = body.as_object_mut() {
                obj.insert("model".into(), json!(pinned));
            }
        }
        st.router.counters.lock().unwrap().passthrough += 1;
        let node = match actual_host {
            Some(h) => h,
            None => st.router.config.read().await.node_for(&model),
        };
        let watch = SlotWatch {
            model: model.clone(),
            node: node.clone(),
            telemetry: Arc::clone(&st.router.telemetry),
        };
        let tracker = if model.is_empty() {
            None
        } else {
            Some(
                st.router
                    .telemetry
                    .begin_stream(model, node.clone(), None),
            )
        };
        drop(ensure_guard);
        let mut resp_headers: Vec<(&str, &str)> = Vec::new();
        if !node.is_empty() {
            resp_headers.push(("x-cuttle-host", node.as_str()));
        }
        if let Some(b) = actual_backend.as_deref().filter(|b| !b.is_empty()) {
            resp_headers.push(("x-cuttle-backend", b));
        }
        inject_cuttle_metadata(
            &mut body,
            upstream_path,
            &node,
            actual_backend.as_deref(),
        );
        let extra = (!resp_headers.is_empty()).then_some(resp_headers.as_slice());
        return forward_upstream(
            upstream_path,
            &headers,
            &body,
            &st.router,
            extra,
            tracker,
            Some(&watch),
            None,
        )
        .await;
    }

    st.router.counters.lock().unwrap().auto_routed += 1;
    // Issue #40: classify the conversation with sticky-tier reuse; the bounded
    // transcript is the fallback for prompt-only callers.
    let empty_msgs: Vec<Value> = Vec::new();
    let body_msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_msgs);
    let tier_header = st.router.config.read().await.tier_header.clone();
    let header_tier = headers
        .get(&tier_header)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let has_body_tools = body
        .get("tools")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    let hit = if body_msgs.is_empty() {
        match header_tier {
            Some(h) => st.router.classify_for_with_header(&[], Some(&h)).await,
            None => {
                let (tier, _conf) = st.router.classify(&prompt).await;
                ClassifyHit {
                    tier,
                    reason: "classified".to_string(),
                }
            }
        }
    } else {
        st.router
            .classify_for_request(body_msgs, has_body_tools, header_tier.as_deref())
            .await
    };
    let tier = hit.tier;
    let aff_key = affinity_session_key(&headers, body_msgs);
    let tier_lock = st.router.ensure_lock(&format!("tier:{tier}"));
    let ensure_guard = tier_lock.lock().await;
    let Some((resolved, host)) = st
        .router
        .pick_model_fit_with_host_for_session(&tier, need_tokens, aff_key.as_deref())
        .await
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "message": "no model available from auto-routing",
                    "type": "routing_error",
                }
            })),
        )
            .into_response();
    };
    let forwarded = {
        let cfg = st.router.config.read().await;
        RouterService::pinned_name(&cfg, &resolved, host.as_deref())
    };
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".into(), json!(forwarded));
    }
    st.router.log_decision_with_reason(
        &prompt,
        &tier,
        &resolved,
        "ensure",
        &[],
        Some(&hit.reason),
    );
    let node = match host {
        Some(h) => h,
        None => st.router.config.read().await.node_for(&resolved),
    };
    let watch = SlotWatch {
        model: resolved.clone(),
        node: node.clone(),
        telemetry: Arc::clone(&st.router.telemetry),
    };
    let tracker = Some(
        st.router
            .telemetry
            .begin_stream(resolved.clone(), node.clone(), Some(tier)),
    );
    drop(ensure_guard);
    let mut resp_headers: Vec<(&str, &str)> = vec![("x-served-model", &resolved)];
    if !node.is_empty() {
        resp_headers.push(("x-cuttle-host", node.as_str()));
    }
    inject_cuttle_metadata(&mut body, upstream_path, &node, None);
    forward_upstream(
        upstream_path,
        &headers,
        &body,
        &st.router,
        Some(resp_headers.as_slice()),
        tracker,
        Some(&watch),
        None,
    )
    .await
}

async fn handle_chat_completions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let empty = Vec::new();
    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);
    let prompt = classify_prompt(msgs);
    handle_model_request(st, headers, body, "/v1/chat/completions", prompt).await
}

async fn handle_messages(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let empty = Vec::new();
    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);
    let prompt = classify_prompt(msgs);
    handle_model_request(st, headers, body, "/v1/messages", prompt).await
}

/// Issue #75: `POST /v1/messages/count_tokens` is pure local arithmetic.
/// It estimates input tokens with the same extraction the classifier uses
/// (`message_text` per message) plus the Anthropic top-level `system` field
/// and tool definitions, then answers `{"input_tokens": n}`. It never
/// resolves `model: auto`, never ensures/loads a model, and never forwards
/// upstream or to the cloud. The response carries `x-cuttle-estimate: true`
/// so consumers can tell the estimate from an engine tokenizer.
async fn handle_count_tokens(Json(body): Json<Value>) -> Response {
    let invalid = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": message},
            })),
        )
            .into_response()
    };
    let Some(msgs) = body.get("messages").and_then(|v| v.as_array()) else {
        return invalid("messages: field is required and must be an array");
    };
    if msgs.is_empty() {
        return invalid("messages: at least one message is required");
    }
    let mut parts: Vec<String> = Vec::new();
    // Anthropic carries `system` outside `messages`; message_text flattens
    // both the string and the text-block-array forms.
    if let Some(sys) = body.get("system") {
        let text = message_text(Some(sys));
        if !text.trim().is_empty() {
            parts.push(text);
        }
    }
    parts.extend(msgs.iter().map(|m| message_text(m.get("content"))));
    // Tool definitions count as prompt text: name, description, schema.
    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        for tool in tools {
            let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let desc = tool.get("description").and_then(|v| v.as_str()).unwrap_or("");
            let schema = tool
                .get("input_schema")
                .map(|s| s.to_string())
                .unwrap_or_default();
            parts.push(format!("{name} {desc} {schema}"));
        }
    }
    // `model` is deliberately ignored: any string, including "auto" or a
    // deployment alias, counts identically.
    let input_tokens = estimate_tokens(&parts.join("\n"));
    let mut resp = (StatusCode::OK, Json(json!({"input_tokens": input_tokens}))).into_response();
    resp.headers_mut().insert(
        HeaderName::from_static("x-cuttle-estimate"),
        HeaderValue::from_static("true"),
    );
    resp
}

async fn handle_responses(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let prompt = extract_responses_prompt(&body);
    handle_model_request(st, headers, body, "/v1/responses", prompt).await
}

async fn handle_passthrough(
    State(st): State<AppState>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let pq = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let url = format!("{}{}", st.router.litellm_url, pq);
    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .unwrap_or(reqwest::Method::GET);
    let mut req = st.router.proxy_client.request(req_method, &url);
    for h in [
        "authorization",
        "x-api-key",
        "anthropic-version",
        "anthropic-beta",
        "content-type",
        "accept",
    ] {
        if let Some(val) = headers.get(h) {
            req = req.header(h, val);
        }
    }
    if matches!(method, Method::POST | Method::PUT | Method::PATCH) && !body.is_empty() {
        req = req.body(body.to_vec());
    }
    // Known gap (issue #33): passthrough responses are not alias-rewritten;
    // only the model-routed forward path canonicalizes echoed `model` names.
    stream_upstream_response(req.send().await, None, None, None, None, None).await
}

pub fn create_app(
    config: Value,
    litellm_url: impl Into<String>,
    port: u16,
    site_path: Option<PathBuf>,
) -> (AxumRouter, Arc<RouterService>) {
    let router = Arc::new(RouterService::with_sticky_path(
        config,
        litellm_url,
        port,
        resolve_sticky_path(),
    ));
    let state = AppState {
        router: router.clone(),
        site_path,
    };
    let app = AxumRouter::new()
        .route("/route", post(handle_route))
        .route("/healthz", get(handle_healthz))
        .route("/telemetry", get(handle_telemetry))
        .route("/schedule", get(handle_schedule))
        .route("/reload", post(handle_reload))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/v1/messages", post(handle_messages))
        .route("/v1/messages/count_tokens", post(handle_count_tokens))
        .route("/v1/responses", post(handle_responses))
        .route("/{*tail}", any(handle_passthrough))
        .with_state(state);
    (app, router)
}

pub async fn run_router(
    config: Value,
    litellm_url: &str,
    host: &str,
    port: u16,
    site_path: Option<PathBuf>,
) -> Result<()> {
    let (app, router) = create_app(config, litellm_url, port, site_path);
    let sched_router = Arc::clone(&router);
    tokio::spawn(async move {
        loop {
            let ctrl_url = sched_router.config.read().await.controller_url.clone();
            sched_router
                .scheduler
                .refresh_from_controller(&sched_router.api_client, &ctrl_url)
                .await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    println!("cuttle router on {host}:{port} → {litellm_url}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

#[cfg(test)]
mod busy_retry_tests {
    //! Issue #16: bounded wait-and-retry on busy 409s from the controller
    //! `/ensure` guard, instead of refusing the explicit request outright.
    use super::*;
    use axum::{routing::post, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn guard_cfg(controller_url: &str, busy_retry_ms: Option<u64>) -> Value {
        let mut v = json!({
            "controller_url": controller_url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"normal": 6000},
        });
        if let Some(b) = busy_retry_ms {
            v["busy_retry_ms"] = json!(b);
        }
        v
    }

    /// Mock `/ensure` whose responses are decided by the call count:
    /// the first `busy_until` calls answer with the oMLX solo-busy 409,
    /// anything else answers 200 loaded on host "studio".
    async fn mock_controller(busy_until: usize) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = {
            let calls = calls.clone();
            Router::new().route(
                "/ensure",
                post(move || {
                    let calls = calls.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if n < busy_until {
                            (
                                StatusCode::CONFLICT,
                                Json(json!({
                                    "model": "mid",
                                    "backend": "omlx",
                                    "error": "busy: solo model requires all memory; other models have active requests",
                                    "busy_models": ["glm-5.3"],
                                })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({"status": "loaded", "host": "studio"})),
                            )
                        }
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), calls)
    }

    async fn mock_controller_fixed(status: u16, payload: Value) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = {
            let calls = calls.clone();
            Router::new().route(
                "/ensure",
                post(move || {
                    let calls = calls.clone();
                    let payload = payload.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::from_u16(status).unwrap(),
                            Json(payload),
                        )
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), calls)
    }

    fn service(cfg: Value) -> RouterService {
        RouterService::with_options(cfg, "http://127.0.0.1:1", 0, Arc::new(TelemetryStore::new_default()), None)
    }

    fn busy_payload() -> Value {
        json!({
            "model": "mid",
            "backend": "omlx",
            "error": "busy: solo model requires all memory; other models have active requests",
            "busy_models": ["glm-5.3"],
        })
    }

    #[tokio::test]
    async fn busy_409_is_retried_and_eventually_succeeds() {
        let (url, calls) = mock_controller(2).await;
        let cfg_value = guard_cfg(&url, Some(1500));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let start = Instant::now();
        let result = router.guard_explicit(&cfg, "mid", None).await;
        let elapsed = start.elapsed();

        assert!(
            matches!(&result, Ok(out) if out.host.as_deref() == Some("studio")),
            "second explicit request must wait out the busy stream, got {result:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3, "ensure asked once, retried twice");
        assert!(
            elapsed < Duration::from_millis(1500),
            "retry must land inside the budget, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn zero_budget_refuses_immediately_without_retrying() {
        let (url, calls) = mock_controller(usize::MAX).await;
        let cfg_value = guard_cfg(&url, Some(0));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let start = Instant::now();
        let result = router.guard_explicit(&cfg, "mid", None).await;
        let elapsed = start.elapsed();

        assert!(result.is_err(), "budget 0 is the documented escape hatch: refuse now");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry when budget is 0");
        assert!(elapsed < Duration::from_millis(500), "refusal must be immediate, took {elapsed:?}");
    }

    #[tokio::test]
    async fn still_busy_after_budget_returns_the_409() {
        let (url, calls) = mock_controller(usize::MAX).await;
        let cfg_value = guard_cfg(&url, Some(450));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let start = Instant::now();
        let result = router.guard_explicit(&cfg, "mid", None).await;
        let elapsed = start.elapsed();

        let refusal = result.expect_err("a permanently busy slot must refuse");
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        assert!(calls.load(Ordering::SeqCst) > 1, "busy 409 must be retried");
        assert!(
            elapsed < Duration::from_millis(1200),
            "retry must stop at the budget, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn non_busy_4xx_is_never_retried() {
        let (url, calls) = mock_controller_fixed(
            400,
            json!({"error": {"message": "malformed ensure request"}}),
        )
        .await;
        let cfg_value = guard_cfg(&url, Some(1500));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let result = router.guard_explicit(&cfg, "mid", None).await;
        let refusal = result.expect_err("400 must surface unchanged");
        assert_eq!(refusal.status(), StatusCode::BAD_REQUEST);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "non-busy 4xx is never retried");
    }

    #[tokio::test]
    async fn permanent_409_is_never_retried() {
        // "insufficient memory" is a real refusal: waiting cannot free memory.
        let (url, calls) = mock_controller_fixed(
            409,
            json!({
                "model": "mid",
                "backend": "omlx",
                "error": "insufficient memory: mid needs 30 GB with headroom, 12 GB free on the engine's soft limit",
                "free_gb": 12.0,
                "needed_gb": 30.0,
            }),
        )
        .await;
        let cfg_value = guard_cfg(&url, Some(1500));
        let router = service(cfg_value.clone());
        let cfg = RouterConfig::from_value(&cfg_value);

        let refusal = router
            .guard_explicit(&cfg, "mid", None)
            .await
            .expect_err("memory refusals must surface");
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "permanent 409 is never retried");
    }

    #[test]
    fn busy_detection_separates_transient_from_permanent_409s() {
        assert!(ensure_refusal_is_busy(&json!({
            "model": "mid", "host": "studio", "status": "busy",
            "error": "busy: 2 in-flight router stream(s) on host 'studio'; refusing to swap",
        })));
        assert!(ensure_refusal_is_busy(&busy_payload()));
        assert!(!ensure_refusal_is_busy(&json!({
            "model": "mid", "status": "unavailable",
            "error": "omlx does not list model glm-5.3",
        })));
        assert!(!ensure_refusal_is_busy(&json!({
            "model": "mid", "status": "no_controllable_placement",
            "error": "no backend can load this model",
        })));
        assert!(!ensure_refusal_is_busy(&json!({
            "model": "mid", "status": "host_memory_cap", "errors": ["cap"],
        })));
        assert!(!ensure_refusal_is_busy(&json!({
            "model": "mid", "backend": "omlx",
            "error": "insufficient memory: mid needs 30 GB with headroom",
        })));
        assert!(!ensure_refusal_is_busy(&Value::Null));
    }
}

#[cfg(test)]
mod issue82_tests {
    //! Issue #82: the request path must not hold the config read guard
    //! across the controller guard await. A config reload (write lock,
    //! e.g. TUI/dashboard/CLI `/reload`) has to acquire while a slow
    //! `/ensure` is in flight, or unrelated requests stall behind it.
    use super::*;
    use axum::Router;
    use tokio::sync::Notify;

    /// Mock controller whose `/ensure` signals arrival, then delays the
    /// response by `delay` — the window in which a held read guard would
    /// block a config writer.
    async fn slow_ensure_controller(delay: Duration) -> (String, Arc<Notify>) {
        let notify = Arc::new(Notify::new());
        let app = {
            let notify = notify.clone();
            Router::new().route(
                "/ensure",
                post(move || {
                    let notify = notify.clone();
                    async move {
                        notify.notify_one();
                        tokio::time::sleep(delay).await;
                        (
                            StatusCode::OK,
                            Json(json!({"status": "loaded", "host": "studio"})),
                        )
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), notify)
    }

    #[tokio::test]
    async fn config_write_acquires_while_slow_ensure_is_in_flight() {
        let (url, ensure_started) = slow_ensure_controller(Duration::from_millis(800)).await;
        let cfg_value = json!({
            "controller_url": url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"normal": 6000},
            "busy_retry_ms": 0,
        });
        let router = Arc::new(RouterService::with_options(
            cfg_value,
            "http://127.0.0.1:1",
            0,
            Arc::new(TelemetryStore::new_default()),
            None,
        ));
        let st = AppState {
            router: router.clone(),
            site_path: None,
        };
        let body = json!({
            "model": "mid",
            "messages": [{"role": "user", "content": "hi"}],
        });
        let request = tokio::spawn(handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "hi".to_string(),
        ));

        // The slow /ensure is now in flight inside the request handler.
        ensure_started.notified().await;

        // A held read guard across the guard_explicit await would keep this
        // write lock waiting for the full controller delay (~800ms).
        let acquired =
            tokio::time::timeout(Duration::from_millis(300), router.config.write()).await;
        assert!(
            acquired.is_ok(),
            "config write lock blocked behind a request-path read guard (issue #82)"
        );
        drop(acquired.unwrap());

        // Upstream (port 1) is unreachable by design; we only care that the
        // spawned request completed rather than deadlocked.
        let _ = request.await;
    }
}

#[cfg(test)]
mod sticky_atomic_tests {
    #![allow(unused_imports)]
    //! Issue #81: sticky-tier persistence must not share one tmp filename
    //! between concurrent flushes (a fixed "json.tmp" lets two writers
    //! interleave and one rename clobber the other mid-write).

    #[test]
    fn concurrent_sticky_writes_never_interleave() {
        use std::path::PathBuf;
        let dir = std::env::temp_dir().join(format!(
            "cuttle-sticky-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sticky.json");

        // Two distinct payloads, written concurrently many times. Whatever
        // wins each rename, the surviving file must be exactly one payload —
        // never a mix of both.
        let a = vec![b'a'; 200_000];
        let b = vec![b'b'; 200_000];
        let pa: PathBuf = path.clone();
        let pb: PathBuf = path.clone();
        let (ca, cb) = (a.clone(), b.clone());
        let ta = std::thread::spawn(move || {
            for _ in 0..20 {
                let _ = crate::router::telemetry::write_atomic(&pa, &ca);
            }
        });
        let tb = std::thread::spawn(move || {
            for _ in 0..20 {
                let _ = crate::router::telemetry::write_atomic(&pb, &cb);
            }
        });
        ta.join().unwrap();
        tb.join().unwrap();

        let got = std::fs::read(&path).unwrap();
        assert!(
            got == a || got == b,
            "torn write: file is {} bytes with mixed content",
            got.len()
        );

        // No tmp leftovers either.
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "tmp leftovers: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod issue81_tests {
    //! Issue #81: the append-only decision log must stay size-bounded. Once
    //! the live file exceeds `log_cap_bytes()`, `log_decision_with_reason`
    //! rotates it to a single `.1` generation and keeps logging into a fresh
    //! live file with the same JSON-lines format.
    use super::*;

    #[test]
    fn decision_log_rotates_once_over_cap_and_keeps_logging() {
        let dir = tempfile::TempDir::new().unwrap();
        let log_path = dir.path().join("decisions.jsonl");

        // Exceed any cap this test binary can resolve (default 50 MB; the
        // telemetry tests only ever set 2 MB) without touching
        // CUTTLE_LOG_CAP_MB, so cap-resolution races cannot affect the test.
        let filler_len = 51 * 1024 * 1024;
        std::fs::write(&log_path, vec![b'x'; filler_len]).unwrap();

        let config = json!({
            "controller_url": "http://127.0.0.1:1",
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
        });
        let mut service = RouterService::new(config, "http://127.0.0.1:1/v1", 4000);
        // Override the env-derived path so the test does not depend on or
        // mutate CUTTLE_DECISION_LOG.
        service.decision_log_path = log_path.clone();

        service.log_decision_with_reason("prompt", "small", "m", "p", &[], None);

        let rotated = dir.path().join("decisions.jsonl.1");
        assert!(rotated.exists(), "over-cap decision log must rotate to .1");
        assert_eq!(
            std::fs::metadata(&rotated).unwrap().len() as usize,
            filler_len,
            "rotation must keep the whole over-cap generation"
        );

        // Logging continues on a fresh live file, same line format.
        let live = std::fs::read_to_string(&log_path).unwrap();
        let entry: Value = live.lines().last().unwrap().parse().unwrap();
        assert_eq!(entry["tier"], "small");
        assert_eq!(entry["prompt_hash"].as_str().unwrap().len(), 16);
    }
}

#[cfg(test)]
mod issue33_tests {
    //! Issue #33: litellm echoes the deployment alias (`model@host`) in
    //! response `model` fields; every client-facing response must carry the
    //! canonical requested name instead.
    use super::*;
    use axum::{routing::post, Json, Router};

    /// Mock litellm that always echoes `model@host` in the response body.
    async fn mock_alias_upstream() -> String {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "id": "cmpl-1",
                    "model": "m@h",
                    "choices": [{"message": {"role": "assistant", "content": "hi"}}],
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn canonical_name_strips_alias_only_when_echoed_carries_one() {
        assert_eq!(canonical_model_name("m", "m@h"), "m");
        assert_eq!(canonical_model_name("m@h", "m@h"), "m");
        assert_eq!(canonical_model_name("m", "m"), "m");
        // Degenerate empty requested name falls back to the echoed base.
        assert_eq!(canonical_model_name("", "m@h"), "m");
    }

    #[tokio::test]
    async fn blocking_response_model_alias_is_rewritten() {
        let url = mock_alias_upstream().await;
        let router = RouterService::new(json!({}), &url, 0);
        let body = json!({"model": "m", "messages": []});
        let resp =
            forward_upstream("/v1/chat/completions", &HeaderMap::new(), &body, &router, None, None, None, None)
                .await;
        let status = resp.status();
        let declared: usize = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .parse()
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["model"], "m");
        assert_eq!(declared, bytes.len(), "Content-Length must match the rewritten bytes");
    }

    #[tokio::test]
    async fn sse_chunks_with_alias_are_rewritten_and_others_pass_through() {
        // Frame 1 and 2 arrive in separate network chunks; frame 2's `model`
        // alias is split across the chunk boundary to prove the carry buffer
        // re-frames correctly. Frame 3 has no '@' and must stay byte-identical.
        let app = {
            let chunks: Vec<Bytes> = vec![
                Bytes::from("data: {\"model\":\"m@h\"}\n\n"),
                Bytes::from("data: {\"mod"),
                Bytes::from("el\":\"m@h\"}\n\n"),
                Bytes::from("data: {\"model\":\"m\"}\n\n"),
                Bytes::from("data: [DONE]\n\n"),
            ];
            Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    let chunks = chunks.clone();
                    async move {
                        let stream = futures_util::stream::iter(
                            chunks.into_iter().map(Ok::<_, std::io::Error>),
                        );
                        let mut resp = Response::new(Body::from_stream(stream));
                        *resp.status_mut() = StatusCode::OK;
                        resp.headers_mut().insert(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/event-stream"),
                        );
                        resp
                    }
                }),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let router = RouterService::new(json!({}), &url, 0);
        let body = json!({"model": "m", "stream": true});
        let resp =
            forward_upstream("/v1/chat/completions", &HeaderMap::new(), &body, &router, None, None, None, None)
                .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(
            text,
            "data: {\"model\":\"m\"}\n\ndata: {\"model\":\"m\"}\n\ndata: {\"model\":\"m\"}\n\ndata: [DONE]\n\n"
        );
    }
}

#[cfg(test)]
mod issue39_tests {
    //! Issue #39: a forward that fails before litellm answers (connect
    //! refused, guard refusal) must leave one `forward_failed` JSON line in
    //! the decision log — same file, same rotation guard, best-effort.
    use super::*;

    fn test_service(log_path: PathBuf) -> RouterService {
        let mut service = RouterService::new(
            json!({
                "controller_url": "http://127.0.0.1:1",
                "tier_order": ["normal"],
                "tiers": {"normal": ["mid"]},
                "criteria": {"normal": "routine coding"},
                "default_tier": "normal",
            }),
            "http://127.0.0.1:1/v1",
            0,
        );
        // Point the decision log at the test's temp file (same override the
        // issue81 tests use) so the test never depends on env globals.
        service.decision_log_path = log_path;
        service
    }

    #[tokio::test]
    async fn refused_upstream_records_one_forward_failed_line() {
        let dir = tempfile::TempDir::new().unwrap();
        let log_path = dir.path().join("decisions.jsonl");
        let service = test_service(log_path.clone());
        // Port 1 on loopback: nothing listens, so the connect is refused
        // before litellm can answer.
        let body = json!({"model": "m", "messages": []});
        let resp = forward_upstream(
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            &service,
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);

        let log = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 1, "exactly one failure record expected: {log}");
        let entry: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(entry["event"], "forward_failed");
        assert_eq!(entry["model"], "m");
        assert_eq!(entry["phase"], "upstream_connect");
        assert!(entry["error"].as_str().is_some_and(|e| !e.is_empty()));
        assert!(entry["ts"].as_f64().is_some());
    }
}

#[cfg(test)]
mod issue26_tests {
    //! Issue #26: the router emits quota events (cloud 402/429) as JSONL to
    //! the run-dir quota-events file the controller's cloud_budget sweep
    //! tails. Local engines never produce quota events, and a burst of the
    //! same (model, status) is throttled to one line per 60 s.
    use super::*;
    use axum::{routing::post, Router};
    use std::path::Path;

    /// Serializes tests that mutate CUTTLE_RUN_DIR (process-global env).
    static RUN_DIR_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Mock upstream that answers every chat completion with `status`.
    async fn mock_status_upstream(status: u16) -> String {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                let mut resp = Response::new(Body::from(
                    json!({ "error": { "message": "mock upstream" } }).to_string(),
                ));
                *resp.status_mut() =
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
                resp
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    fn cloud_service(upstream: &str) -> RouterService {
        RouterService::new(
            json!({
                "controller_url": "http://127.0.0.1:1",
                "tier_order": ["normal"],
                "tiers": {"normal": ["cloudy"]},
                "criteria": {"normal": "routine coding"},
                "default_tier": "normal",
                "cloud_models": ["cloudy"],
                "model_nodes": {"cloudy": "provider-x"},
            }),
            upstream,
            0,
        )
    }

    fn quota_lines(run_dir: &Path) -> Vec<Value> {
        let path = run_dir.join("quota-events.jsonl");
        match std::fs::read_to_string(&path) {
            Ok(text) => text
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[tokio::test]
    async fn cloud_402_writes_one_quota_line_under_the_run_dir() {
        let _guard = RUN_DIR_LOCK.lock().await;
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("CUTTLE_RUN_DIR", dir.path());
        let url = mock_status_upstream(402).await;
        let service = cloud_service(&url);
        let body = json!({"model": "cloudy", "messages": []});
        let resp = forward_upstream(
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            &service,
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);

        // (d) The file lands under the CUTTLE_RUN_DIR the test set.
        let events = quota_lines(dir.path());
        assert_eq!(events.len(), 1, "exactly one quota line expected");
        assert_eq!(events[0]["model"], "cloudy");
        assert_eq!(events[0]["provider"], "provider-x");
        assert_eq!(events[0]["status"], 402);
        assert!(events[0]["ts"].as_f64().is_some());
    }

    #[tokio::test]
    async fn second_402_within_throttle_window_writes_nothing() {
        let _guard = RUN_DIR_LOCK.lock().await;
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("CUTTLE_RUN_DIR", dir.path());
        let url = mock_status_upstream(402).await;
        let service = cloud_service(&url);
        let body = json!({"model": "cloudy", "messages": []});
        for _ in 0..3 {
            let _ = forward_upstream(
                "/v1/chat/completions",
                &HeaderMap::new(),
                &body,
                &service,
                None,
                None,
                None,
                None,
            )
            .await;
        }
        // One line for the burst; the throttle drops the rest.
        assert_eq!(quota_lines(dir.path()).len(), 1);
    }

    #[tokio::test]
    async fn local_429_is_not_a_quota_event() {
        let _guard = RUN_DIR_LOCK.lock().await;
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("CUTTLE_RUN_DIR", dir.path());
        let url = mock_status_upstream(429).await;
        let service = cloud_service(&url);
        // "localm" is absent from cloud_models: a local engine, not a quota
        // event, even on 429.
        let body = json!({"model": "localm", "messages": []});
        let resp = forward_upstream(
            "/v1/chat/completions",
            &HeaderMap::new(),
            &body,
            &service,
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            quota_lines(dir.path()).is_empty(),
            "local 429 must never reach the quota-events file"
        );
    }
}

#[cfg(test)]
mod issue75_tests {
    //! Issue #75: `POST /v1/messages/count_tokens` answers with a local
    //! estimate and never touches the controller, the engine, or the cloud.
    //! Every test below points both the controller and the litellm upstream
    //! at a mock that PANICS on any request, so a successful 200 proves the
    //! endpoint did pure local arithmetic.
    use super::*;

    /// Mock controller/upstream that panics if it is ever hit. A panic in an
    /// axum handler kills the connection task, so the client sees a transport
    /// error instead of a response — the 200 assertions below are the proof.
    fn panic_handler() -> Response {
        panic!("issue75: count_tokens must never contact controller or upstream")
    }

    async fn panic_on_any_request() -> String {
        let app = AxumRouter::new().fallback(|| async move { panic_handler() });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    /// Full router app whose controller_url and litellm_url both point at the
    /// panic mock; the app is served on an ephemeral port.
    async fn served_count_tokens_app() -> String {
        let mock = panic_on_any_request().await;
        let cfg = json!({
            "controller_url": mock,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
        });
        let (app, _) = create_app(cfg, mock, 0, None);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    fn sample_body(model: &str) -> Value {
        json!({
            "model": model,
            "system": "You are a concise assistant.",
            "messages": [
                {"role": "user", "content": "Summarize the tradeoffs of SQLite vs Postgres."},
                {"role": "assistant", "content": [{"type": "text", "text": "SQLite embeds; Postgres serves."}]},
            ],
            "tools": [{
                "name": "get_weather",
                "description": "Fetch current weather for a city.",
                "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}},
            }],
        })
    }

    #[tokio::test]
    async fn counts_system_messages_and_tools_with_estimate_header() {
        let base = served_count_tokens_app().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!("{base}/v1/messages/count_tokens"))
            .json(&sample_body("claude-sonnet-4-5"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("x-cuttle-estimate")
                .and_then(|v| v.to_str().ok()),
            Some("true"),
            "estimate responses must be flagged so consumers can tell them from an engine tokenizer"
        );
        let body: Value = resp.json().await.unwrap();
        let tokens = body["input_tokens"].as_u64().expect("input_tokens field");
        assert!(tokens > 0, "system + messages + tools must count: {body}");
    }

    #[tokio::test]
    async fn invalid_body_is_400() {
        let base = served_count_tokens_app().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for bad in [
            json!({"model": "auto"}),
            json!({"model": "auto", "messages": "nope"}),
        ] {
            let resp = client
                .post(format!("{base}/v1/messages/count_tokens"))
                .json(&bad)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "body {bad}");
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["error"]["type"], "invalid_request_error");
        }
    }

    #[tokio::test]
    async fn model_auto_counts_identically_to_a_named_model() {
        let base = served_count_tokens_app().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let extra = json!({
            "role": "user",
            "content": "And which should I pick for a local-first app?",
        });
        let mut auto = sample_body("auto");
        auto["messages"].as_array_mut().unwrap().push(extra.clone());
        let mut named = sample_body("claude-sonnet-4-5");
        named["messages"].as_array_mut().unwrap().push(extra);
        let a: Value = client
            .post(format!("{base}/v1/messages/count_tokens"))
            .json(&auto)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let n: Value = client
            .post(format!("{base}/v1/messages/count_tokens"))
            .json(&named)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(a["input_tokens"], n["input_tokens"], "`model` must not affect the count");
    }
}

#[cfg(test)]
mod issue88_tests {
    //! Issue #88: `model: auto` must not pay a decisioning-model round-trip on
    //! every turn of a conversation. The first successful classification is
    //! sticky for the whole conversation and continuations ride it at zero
    //! round-trips. A failed classification (decisioning down or unparseable)
    //! falls back to the heuristic but must never be cached as if the
    //! classifier had agreed — that would poison the session.
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn config_fixture(dec_url: &str) -> Value {
        json!({
            "decisioning_url": dec_url,
            "decisioning_model": "decider",
            "tier_order": ["trivial", "normal", "heavy"],
            "tiers": {
                "trivial": ["small"],
                "normal": ["mid"],
                "heavy": ["big"],
            },
            "criteria": {
                "trivial": "small fast answers",
                "normal": "routine coding",
                "heavy": "frontier judgment",
            },
            "default_tier": "normal",
        })
    }

    /// Counting mock decisioning endpoint: counts every POST and answers the
    /// given tier while `healthy`, otherwise unparseable garbage that forces
    /// the heuristic fallback.
    async fn counting_decider(
        healthy_tier: &'static str,
    ) -> (String, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicBool::new(true));
        let c = Arc::clone(&calls);
        let h = Arc::clone(&healthy);
        let app = AxumRouter::new().route(
            "/v1/chat/completions",
            post(move || {
                let c = Arc::clone(&c);
                let h = Arc::clone(&h);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    let content = if h.load(Ordering::SeqCst) {
                        format!(r#"{{"tier": "{healthy_tier}", "confidence": 0.9}}"#)
                    } else {
                        "sorry, I cannot answer that".to_string()
                    };
                    Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": content}}]
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}/v1"), calls, healthy)
    }

    fn router_for(dec_url: String) -> RouterService {
        RouterService::with_sticky_path(
            config_fixture(&dec_url),
            "http://127.0.0.1:1/v1",
            4000,
            None,
        )
    }

    fn msg(role: &str, content: &str) -> Value {
        json!({"role": role, "content": content})
    }

    #[tokio::test]
    async fn two_turns_of_one_conversation_call_decisioning_exactly_once() {
        let (url, calls, _healthy) = counting_decider("heavy").await;
        let service = router_for(url);
        let turn1 = vec![msg(
            "user",
            "Design and architect a cross-repo migration strategy for the cluster controller.",
        )];
        let hit1 = service.classify_for_request(&turn1, false, None).await;
        assert_eq!(hit1.tier, "heavy");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "conversation start classifies once"
        );

        // A substantive (non-stub) continuation of the SAME conversation.
        let turn2 = vec![
            msg(
                "user",
                "Design and architect a cross-repo migration strategy for the cluster controller.",
            ),
            msg("assistant", "Here is the migration plan..."),
            msg(
                "user",
                "Now add rollout tests for each phase of that plan.",
            ),
        ];
        let hit2 = service.classify_for_request(&turn2, false, None).await;
        assert_eq!(hit2.tier, "heavy", "continuation rides the conversation tier");
        assert!(
            hit2.reason.starts_with("sticky"),
            "reason must name sticky reuse: {}",
            hit2.reason
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "continuation must not pay a classifier round-trip"
        );
    }

    #[tokio::test]
    async fn a_new_conversation_classifies_again() {
        let (url, calls, _healthy) = counting_decider("heavy").await;
        let service = router_for(url);
        let conv_a = vec![msg(
            "user",
            "Design and architect a cross-repo migration strategy for the cluster controller.",
        )];
        service.classify_for_request(&conv_a, false, None).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let conv_b = vec![msg(
            "user",
            "Summarise yesterday's standup notes into three bullet points.",
        )];
        let hit_b = service.classify_for_request(&conv_b, false, None).await;
        assert_eq!(hit_b.tier, "heavy");
        assert!(
            !hit_b.reason.starts_with("sticky"),
            "new conversation must not ride a stale tier: {}",
            hit_b.reason
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a new conversation must classify"
        );
    }

    #[tokio::test]
    async fn failed_classification_falls_back_without_poisoning_the_next_turn() {
        let (url, calls, healthy) = counting_decider("heavy").await;
        healthy.store(false, Ordering::SeqCst);
        let service = router_for(url);
        let turn1 = vec![msg("user", "fix the typo in readme")];
        let hit1 = service.classify_for_request(&turn1, false, None).await;
        assert_eq!(
            hit1.tier, "normal",
            "failed classification falls back to the heuristic (default tier), \n             not the classifier's answer"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Decisioning recovers. The failed turn must NOT have cached its
        // heuristic tier, so the next turn reclassifies for real.
        healthy.store(true, Ordering::SeqCst);
        let turn2 = vec![
            msg("user", "fix the typo in readme"),
            msg("assistant", "fixed"),
            msg(
                "user",
                "also update the changelog entry for today's release",
            ),
        ];
        let hit2 = service.classify_for_request(&turn2, false, None).await;
        assert_eq!(
            hit2.tier, "heavy",
            "recovered classifier must win on the next turn"
        );
        assert!(
            !hit2.reason.starts_with("sticky"),
            "a poisoned cache would ride a stale tier: {}",
            hit2.reason
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod issue79_guard_tests {
    //! Issue #79: the context guard must measure the whole conversation
    //! payload — the same sum `/route` reports — not just the last user
    //! turn. A 200k-token transcript ending in "ok" must not slip past a
    //! small context model.
    use super::*;

    fn guard_state(context_limit: u64) -> AppState {
        let cfg_value = json!({
            "controller_url": "http://127.0.0.1:1",
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "contexts": {"mid": context_limit},
            "wait_ms": {"mid": 0},
        });
        let router = RouterService::new(cfg_value, "http://127.0.0.1:1/v1", 0);
        AppState {
            router: Arc::new(router),
            site_path: None,
        }
    }

    async fn body_of(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn long_conversation_with_short_last_turn_is_refused() {
        // 2000 chars ≈ 516 tokens against a 200-token window; the last turn
        // is "ok", which the old last-user-turn-only guard measured.
        let st = guard_state(200);
        let body = json!({
            "model": "mid",
            "messages": [
                {"role": "user", "content": "x".repeat(2_000)},
                {"role": "assistant", "content": "sure"},
                {"role": "user", "content": "ok"},
            ],
        });
        let resp = handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "ok".to_string(),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "the full transcript overflows the 200-token window; the guard must refuse before forwarding"
        );
        let parsed = body_of(resp).await;
        assert_eq!(parsed["error"]["type"], "context_length_error");
        assert!(
            parsed["error"]["needed_tokens"].as_u64().unwrap() > 200,
            "needed_tokens must reflect the whole conversation: {parsed}"
        );
    }

    #[tokio::test]
    async fn short_conversation_still_passes_the_guard() {
        let st = guard_state(200);
        let body = json!({
            "model": "mid",
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
                {"role": "user", "content": "ok"},
            ],
        });
        let resp = handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "ok".to_string(),
        )
        .await;
        // The guard passes; the forward to the unreachable litellm (port 1)
        // proves the request left the guard intact.
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn prompt_only_path_is_unchanged() {
        // No messages: the guard still measures the prompt string alone.
        let st = guard_state(200);
        let body = json!({"model": "mid", "messages": []});
        let resp = handle_model_request(
            st,
            HeaderMap::new(),
            body,
            "/v1/chat/completions",
            "x".repeat(2_000),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

#[cfg(test)]
mod issue23_reason_tests {
    //! Issue #23: the router says why. `/route` names the cause of every
    //! skipped fallback candidate, and guard 409s carry a `reason`
    //! alongside the controller's error string.
    use super::*;
    use axum::{routing::post, Json, Router};

    /// Mock controller whose `/ensure` always answers the oMLX busy 409.
    async fn busy_ensure_controller() -> String {
        let app = Router::new().route(
            "/ensure",
            post(|| async {
                (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "model": "mid",
                        "status": "busy",
                        "error": "busy: solo model requires all memory; other models have active requests",
                        "busy_models": ["glm-5.3"],
                    })),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn route_names_the_cause_of_skipped_fallback_candidates() {
        let url = busy_ensure_controller().await;
        let cfg_value = json!({
            "controller_url": url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["small", "mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"default": 0},
            "busy_retry_ms": 0,
        });
        let router = RouterService::new(cfg_value, "http://127.0.0.1:1/v1", 0);
        let res = router
            .route_payload(
                &json!({"messages": [{"role": "user", "content": "fix the typo in readme"}]}),
                None,
            )
            .await;
        // Both candidates dry-run to the busy 409; the last tier member is
        // picked, and the skipped candidate must be named with its cause.
        assert_eq!(res["model"], "mid");
        let skips = res["fallbacks_skipped"]
            .as_array()
            .unwrap_or_else(|| panic!("route must report skipped candidates: {res}"));
        assert!(
            skips
                .iter()
                .any(|s| s.as_str() == Some("fallback: small skipped (busy)")),
            "skipped candidates must be named with their cause: {skips:?}"
        );
    }

    #[tokio::test]
    async fn guard_409_carries_a_reason_beside_the_error_string() {
        let url = busy_ensure_controller().await;
        let cfg_value = json!({
            "controller_url": url,
            "tier_order": ["normal"],
            "tiers": {"normal": ["mid"]},
            "criteria": {"normal": "routine coding"},
            "default_tier": "normal",
            "wait_ms": {"mid": 6000},
            "busy_retry_ms": 0,
        });
        let router = RouterService::new(cfg_value.clone(), "http://127.0.0.1:1/v1", 0);
        let cfg = RouterConfig::from_value(&cfg_value);
        let refusal = router
            .guard_explicit(&cfg, "mid", None)
            .await
            .expect_err("a busy slot with zero budget must refuse");
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(refusal.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            parsed["reason"].as_str(),
            Some("busy: solo model requires all memory; other models have active requests"),
            "the refusal must carry a reason beside the controller error: {parsed}"
        );
    }

    #[tokio::test]
    async fn host_affinity_remembers_and_forwards_preferred_host_to_ensure() {
        let seen_pref = Arc::new(Mutex::new(None::<String>));
        let seen_pref_srv = Arc::clone(&seen_pref);
        let app = AxumRouter::new().route(
            "/ensure",
            post(move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                let seen = Arc::clone(&seen_pref_srv);
                async move {
                    *seen.lock().unwrap() = q.get("preferred_host").cloned();
                    Json(json!({"host": "studio", "backend": "omlx", "status": "loaded"}))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg_value = json!({
            "controller_url": format!("http://{addr}"),
            "busy_retry_ms": 1500,
            "tiers": {"normal": ["mid"]},
            "wait_ms": {"default": 1500}
        });
        let router = RouterService::new(cfg_value.clone(), "http://127.0.0.1:4001", 4000);
        let cfg = RouterConfig::from_value(&cfg_value);

        router.remember_host("sess-1", "mid", "studio");
        let pref = router.preferred_host("sess-1", "mid");
        assert_eq!(pref.as_deref(), Some("studio"));

        let outcome = router
            .guard_explicit(&cfg, "mid", pref.as_deref())
            .await
            .unwrap();
        assert_eq!(outcome.host.as_deref(), Some("studio"));
        assert_eq!(outcome.backend.as_deref(), Some("omlx"));
        assert_eq!(seen_pref.lock().unwrap().as_deref(), Some("studio"));
    }

    #[test]
    fn inject_cuttle_metadata_merges_on_openai_and_skips_anthropic_messages() {
        let mut openai = json!({
            "model": "qwen4-35b",
            "metadata": {"trace_id": "abc"}
        });
        inject_cuttle_metadata(&mut openai, "/v1/chat/completions", "studio", Some("omlx"));
        assert_eq!(openai["metadata"]["trace_id"], "abc");
        assert_eq!(openai["metadata"]["cuttle_host"], "studio");
        assert_eq!(openai["metadata"]["cuttle_backend"], "omlx");

        let mut anthropic = json!({
            "model": "qwen4-35b",
            "metadata": {"user_id": "u1"}
        });
        inject_cuttle_metadata(&mut anthropic, "/v1/messages", "studio", Some("omlx"));
        assert!(anthropic["metadata"].get("cuttle_host").is_none());
    }

    #[tokio::test]
    async fn concurrent_explicit_ensures_serialize_slot_reservation() {
        let app = AxumRouter::new().route(
            "/ensure",
            post(move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                let inflight = q.get("inflight").cloned().unwrap_or_default();
                if inflight.contains("framework=1") {
                    Json(json!({"host": "studio", "backend": "omlx", "status": "loaded"}))
                } else {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Json(json!({"host": "framework", "backend": "llama_swap", "status": "loaded"}))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg_value = json!({
            "controller_url": format!("http://{addr}"),
            "busy_retry_ms": 1500,
            "tiers": {"normal": ["mid"]},
            "wait_ms": {"default": 1500}
        });
        let router = Arc::new(RouterService::new(cfg_value.clone(), "http://127.0.0.1:4001", 4000));
        let cfg = RouterConfig::from_value(&cfg_value);

        let r1 = Arc::clone(&router);
        let c1 = cfg.clone();
        let r2 = Arc::clone(&router);
        let c2 = cfg.clone();

        let reserve = |r: Arc<RouterService>, c: RouterConfig| async move {
            let lock = r.ensure_lock("mid");
            let guard = lock.lock().await;
            let outcome = r.guard_explicit(&c, "mid", None).await.unwrap();
            let host = outcome.host.unwrap();
            let tracker = r.telemetry.begin_stream("mid", host.clone(), None);
            drop(guard);
            (host, tracker)
        };

        let ((h1, _t1), (h2, _t2)) = tokio::join!(reserve(r1, c1), reserve(r2, c2));
        let mut hosts = vec![h1, h2];
        hosts.sort();
        assert_eq!(hosts, vec!["framework".to_string(), "studio".to_string()]);
    }
}
