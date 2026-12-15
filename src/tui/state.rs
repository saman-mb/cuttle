use chrono::{DateTime, Local};
use serde_json::Value;
use serde_yaml_ng::{Mapping, Value as YamlValue};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::proc;
use crate::schema::Site;
use crate::vitals::{aggregate_cluster_vitals, ClusterVitals, NodeVitals};

#[derive(Debug, Clone, PartialEq)]
pub struct NodeStatsRow {
    pub node: String,
    pub requests: u64,
    pub avg_tps: Option<f64>,
    pub max_tps: Option<f64>,
    pub last_tps: Option<f64>,
    pub ttft_p50_ms: Option<f64>,
    pub completion_tokens: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelTelemetry {
    pub active_streams: u64,
    pub phase: Option<String>,
    pub live_tps: Option<f64>,
    pub avg_tps: Option<f64>,
    pub max_tps: Option<f64>,
    pub max_tps_node: Option<String>,
    pub ttft_p50_ms: Option<f64>,
    pub ttft_p95_ms: Option<f64>,
    pub cache_hit_pct: Option<f64>,
    pub requests: u64,
    pub completion_tokens: u64,
    pub idle_seconds: Option<f64>,
    pub eviction_remaining_s: Option<f64>,
    pub tps_history: Vec<u64>,
    pub by_node: Vec<NodeStatsRow>,
    pub engine_avg_tps: Option<f64>,
    pub engine_cache_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveStreamRow {
    pub id: u64,
    pub model: String,
    pub node: String,
    pub tier: Option<String>,
    pub phase: String,
    pub elapsed_ms: f64,
    pub ttft_ms: Option<f64>,
    pub live_tps: Option<f64>,
    pub completion_tokens: u64,
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecentRequestRow {
    pub id: u64,
    pub time_str: String,
    pub model: String,
    pub node: String,
    pub tier: Option<String>,
    pub ttft_ms: Option<f64>,
    pub duration_ms: f64,
    pub tps: Option<f64>,
    pub completion_tokens: u64,
    pub cache_hit_pct: Option<f64>,
    pub status: u16,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TelemetrySummary {
    pub active_count: usize,
    pub cluster_live_tps: f64,
    pub cluster_tps_history: Vec<u64>,
    pub cluster_tps_history_5m: Vec<u64>,
    pub cluster_5m_min_tps: Option<f64>,
    pub cluster_5m_max_tps: Option<f64>,
    pub cluster_avg_prefill_tps: Option<f64>,
    pub total_tokens_served: u64,
    pub active_streams: Vec<ActiveStreamRow>,
    pub recent_requests: Vec<RecentRequestRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackendRow {
    pub key: String,
    pub host: String,
    pub backend: String,
    pub state_word: String,
    pub loaded_gb: f64,
    pub used_gb: Option<f64>,
    pub max_gb: Option<f64>,
    pub soft_gb: Option<f64>,
    pub hard_gb: Option<f64>,
    pub pressure: Option<String>,
    pub headroom_gb: Option<f64>,
    pub active_requests: u64,
    pub live_tps: f64,
    pub loaded_models: Vec<String>,
    pub pid: Option<u64>,
    pub error: Option<String>,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    pub key: (String, String),
    pub name: String,
    pub memory_gb: Option<f64>,
    pub backend: String,
    pub host: String,
    pub placement_kind: String,
    pub is_loaded: bool,
    pub backend_state: String,
    pub model_id: String,
    pub manual: bool,
    pub telemetry: ModelTelemetry,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FleetSummary {
    pub total_backends: usize,
    pub serving: usize,
    pub on_demand: usize,
    pub idle: usize,
    pub down: usize,
    pub total_loaded_gb: f64,
    pub decisioning: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewState {
    pub backends: Vec<BackendRow>,
    pub models: Vec<ModelRow>,
    pub summary: FleetSummary,
    pub telemetry: TelemetrySummary,
    pub nodes: Vec<NodeVitals>,
    pub coordinator: Option<String>,
    pub cluster_vitals: ClusterVitals,
    pub idle_minutes: f64,
    pub headroom_gb: f64,
    pub local_only: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct EngineModelInfo {
    idle_seconds: Option<f64>,
    active_requests: u64,
    prefilling: u64,
    generating: u64,
    engine_avg_tps: Option<f64>,
    engine_cache_pct: Option<f64>,
    requests: u64,
    completion_tokens: u64,
}

fn backend_state_word(entry: &Value) -> String {
    let supervise = entry
        .get("capabilities")
        .and_then(|c| c.get("supervise"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let err = entry
        .get("error")
        .filter(|v| !v.is_null())
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let has_models = entry
        .get("models")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());

    if err.is_some() && supervise {
        "on demand".to_string()
    } else if err.is_some() {
        "down".to_string()
    } else if has_models {
        "serving".to_string()
    } else if supervise {
        "on demand".to_string()
    } else {
        "idle".to_string()
    }
}

pub fn summarize(controller_state: &Value, router_health: &Value) -> ViewState {
    let idle_minutes = controller_state
        .get("idle_minutes")
        .and_then(|v| v.as_f64())
        .unwrap_or(15.0);
    let configured_headroom = controller_state
        .get("headroom_gb")
        .and_then(|v| v.as_f64())
        .unwrap_or(8.0);
    let local_only = router_health
        .get("local_only")
        .and_then(|v| v.as_bool())
        .or_else(|| controller_state.get("local_only").and_then(|v| v.as_bool()))
        .unwrap_or(false);

    let mut backends = Vec::new();
    let mut backend_lookup: HashMap<String, BackendRow> = HashMap::new();
    let mut engine_info: HashMap<(String, String), EngineModelInfo> = HashMap::new();

    if let Some(bmap) = controller_state.get("backends").and_then(|v| v.as_object()) {
        for (key, entry) in bmap {
            let word = backend_state_word(entry);
            let models_arr = entry
                .get("models")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let loaded_models: Vec<String> = models_arr
                .iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(ToString::to_string))
                .collect();
            for m in &models_arr {
                if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                    let info = engine_info
                        .entry((key.clone(), id.to_string()))
                        .or_default();
                    info.idle_seconds = m.get("idle_seconds").and_then(|v| v.as_f64());
                    info.active_requests = m
                        .get("active_requests")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    info.prefilling = m.get("prefilling").and_then(|v| v.as_u64()).unwrap_or(0);
                    info.generating = m.get("generating").and_then(|v| v.as_u64()).unwrap_or(0);
                }
            }
            if let Some(umap) = entry.get("usage_by_model").and_then(|v| v.as_object()) {
                for (id, u) in umap {
                    let info = engine_info
                        .entry((key.clone(), id.clone()))
                        .or_default();
                    info.engine_avg_tps = u.get("generation_tps").and_then(|v| v.as_f64());
                    info.engine_cache_pct = u.get("cache_efficiency").and_then(|v| v.as_f64());
                    info.requests = u.get("requests").and_then(|v| v.as_u64()).unwrap_or(0);
                    info.completion_tokens = u
                        .get("completion_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                }
            }

            let loaded_raw: f64 = models_arr
                .iter()
                .filter_map(|m| m.get("size_gb").and_then(|v| v.as_f64()))
                .sum();
            let loaded_gb = if loaded_raw == 0.0 {
                0.0
            } else {
                (loaded_raw * 10.0).round() / 10.0
            };

            let host = entry
                .get("host")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| key.split('/').next().unwrap_or(""))
                .to_string();
            let backend = entry
                .get("backend")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| key.split('/').next_back().unwrap_or(""))
                .to_string();
            let used_gb = entry.get("used_gb").and_then(|v| v.as_f64());
            let max_gb = entry.get("max_gb").and_then(|v| v.as_f64());
            let soft_gb = entry.get("soft_gb").and_then(|v| v.as_f64());
            let hard_gb = entry.get("hard_gb").and_then(|v| v.as_f64());
            let headroom_gb = match (used_gb, max_gb) {
                (Some(u), Some(m)) if m > 0.0 => Some(((m - u).max(0.0) * 10.0).round() / 10.0),
                _ => None,
            };

            let row = BackendRow {
                key: key.clone(),
                host,
                backend,
                state_word: word,
                loaded_gb,
                used_gb,
                max_gb,
                soft_gb,
                hard_gb,
                pressure: entry
                    .get("pressure")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
                headroom_gb,
                active_requests: entry
                    .get("active_requests")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                live_tps: 0.0,
                loaded_models,
                pid: entry.get("pid").and_then(|v| v.as_u64()),
                error: entry
                    .get("error")
                    .filter(|v| !v.is_null())
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
                hint: entry
                    .get("hint")
                    .filter(|v| !v.is_null())
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
            };
            backend_lookup.insert(key.clone(), row.clone());
            backends.push(row);
        }
    }
    backends.sort_by(|a, b| a.key.cmp(&b.key));

    let mut models = Vec::new();
    if let Some(mmap) = controller_state.get("models").and_then(|v| v.as_object()) {
        for (name, info) in mmap {
            let mem = info.get("memory_gb").and_then(|v| v.as_f64());
            let placements = info
                .get("placements")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if placements.is_empty() {
                models.push(ModelRow {
                    key: (name.clone(), "cloud/cloud".to_string()),
                    name: name.clone(),
                    memory_gb: mem,
                    backend: "cloud".to_string(),
                    host: "cloud".to_string(),
                    placement_kind: "cloud".to_string(),
                    is_loaded: false,
                    backend_state: if local_only {
                        "disabled".to_string()
                    } else {
                        "cloud".to_string()
                    },
                    model_id: name.clone(),
                    manual: false,
                    telemetry: ModelTelemetry::default(),
                });
                continue;
            }
            for p in placements {
                let host = p
                    .get("host")
                    .and_then(|v| v.as_str())
                    .unwrap_or("-")
                    .to_string();
                let backend = p
                    .get("backend")
                    .and_then(|v| v.as_str())
                    .unwrap_or("-")
                    .to_string();
                let model_id = p
                    .get("model_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(name)
                    .to_string();
                let manual = p.get("manual").and_then(|v| v.as_bool()).unwrap_or(false);
                let kind = p.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let placement_kind = if kind == "supervised" {
                    "on demand".to_string()
                } else if manual {
                    "manual".to_string()
                } else {
                    "routed".to_string()
                };
                let bkey = format!("{host}/{backend}");
                let brow = backend_lookup.get(&bkey);
                let is_loaded = brow
                    .is_some_and(|b| b.loaded_models.iter().any(|id| id == &model_id));
                let backend_state = if is_loaded {
                    "loaded".to_string()
                } else {
                    match brow.map(|b| b.state_word.as_str()) {
                        Some("down") => "down".to_string(),
                        Some("on demand") => "on demand".to_string(),
                        Some("serving") | Some("idle") => "available".to_string(),
                        _ => "unknown".to_string(),
                    }
                };

                let mut telemetry = ModelTelemetry::default();
                if let Some(eng) = engine_info.get(&(bkey.clone(), model_id.clone())) {
                    telemetry.idle_seconds = eng.idle_seconds;
                    if is_loaded {
                        if let Some(idle_s) = eng.idle_seconds {
                            let ttl_s = (idle_minutes * 60.0).max(0.0);
                            telemetry.eviction_remaining_s = Some((ttl_s - idle_s).max(0.0));
                        }
                    }
                    telemetry.active_streams = eng.active_requests;
                    if eng.active_requests > 0 {
                        telemetry.phase = if eng.generating > 0 {
                            Some("streaming".to_string())
                        } else if eng.prefilling > 0 {
                            Some("prefill".to_string())
                        } else {
                            None
                        };
                    }
                    telemetry.engine_avg_tps = eng.engine_avg_tps;
                    telemetry.engine_cache_pct = eng.engine_cache_pct;
                    telemetry.avg_tps = eng.engine_avg_tps;
                    telemetry.cache_hit_pct = eng.engine_cache_pct;
                    telemetry.requests = eng.requests;
                    telemetry.completion_tokens = eng.completion_tokens;
                }

                models.push(ModelRow {
                    key: (name.clone(), bkey),
                    name: name.clone(),
                    memory_gb: mem,
                    backend,
                    host,
                    placement_kind,
                    is_loaded,
                    backend_state,
                    model_id,
                    manual,
                    telemetry,
                });
            }
        }
    }
    models.sort_by(|a, b| a.key.cmp(&b.key));

    let serving = backends
        .iter()
        .filter(|b| b.state_word == "serving")
        .count();
    let on_demand = backends
        .iter()
        .filter(|b| b.state_word == "on demand")
        .count();
    let idle = backends.iter().filter(|b| b.state_word == "idle").count();
    let down = backends
        .iter()
        .filter(|b| b.state_word == "down" || b.state_word == "error")
        .count();
    let total_raw: f64 = backends.iter().map(|b| b.loaded_gb).sum();
    let total_loaded_gb = if total_raw == 0.0 {
        0.0
    } else {
        (total_raw * 10.0).round() / 10.0
    };
    let decisioning = router_health
        .get("decisioning")
        .and_then(|v| v.as_str())
        .or_else(|| {
            controller_state
                .get("decisioning")
                .and_then(|v| v.as_str())
        })
        .unwrap_or("heuristic")
        .to_string();

    let error = controller_state
        .get("error")
        .filter(|v| !v.is_null())
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let mut nodes: Vec<NodeVitals> = Vec::new();
    if let Some(nmap) = controller_state.get("nodes").and_then(|v| v.as_object()) {
        for (host, nv) in nmap {
            if let Ok(mut parsed) = serde_json::from_value::<NodeVitals>(nv.clone()) {
                if parsed.host.is_empty() {
                    parsed.host = host.clone();
                }
                nodes.push(parsed);
            }
        }
    }
    nodes.sort_by(|a, b| a.host.cmp(&b.host));

    // The coordinator is the node the controller collects vitals from in-process;
    // every other node was reached over ssh or by an enrolled agent.
    let coordinator = nodes
        .iter()
        .find(|n| n.source == "local")
        .map(|n| n.host.clone());

    let cluster_vitals = controller_state
        .get("cluster_vitals")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value::<ClusterVitals>(v.clone()).ok())
        .unwrap_or_else(|| aggregate_cluster_vitals(&nodes));

    ViewState {
        backends,
        models,
        summary: FleetSummary {
            total_backends: backends_len_from(&backend_lookup),
            serving,
            on_demand,
            idle,
            down,
            total_loaded_gb,
            decisioning,
        },
        telemetry: TelemetrySummary::default(),
        nodes,
        coordinator,
        cluster_vitals,
        idle_minutes,
        headroom_gb: configured_headroom,
        local_only,
        error,
    }
}

pub fn apply_telemetry(view: &mut ViewState, telemetry: &Value) {
    let Some(obj) = telemetry.as_object() else {
        return;
    };
    if obj.is_empty() {
        return;
    }

    let active_count = obj
        .get("active_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let cluster_live_tps = obj
        .get("cluster_live_tps")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let cluster_tps_history = obj
        .get("cluster_tps_history")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_u64()).collect())
        .unwrap_or_default();
    let cluster_tps_history_5m = obj
        .get("cluster_tps_history_5m")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_u64()).collect())
        .unwrap_or_default();
    let cluster_5m_min_tps = obj.get("cluster_5m_min_tps").and_then(|v| v.as_f64());
    let cluster_5m_max_tps = obj.get("cluster_5m_max_tps").and_then(|v| v.as_f64());
    let cluster_avg_prefill_tps = obj
        .get("cluster_avg_prefill_tps")
        .and_then(|v| v.as_f64());
    let total_tokens_served = obj
        .get("total_tokens_served")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let active_streams: Vec<ActiveStreamRow> = obj
        .get("active_streams")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    Some(ActiveStreamRow {
                        id: s.get("id")?.as_u64()?,
                        model: s.get("model")?.as_str()?.to_string(),
                        node: s
                            .get("node")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string(),
                        tier: s
                            .get("tier")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string),
                        phase: s
                            .get("phase")
                            .and_then(|v| v.as_str())
                            .unwrap_or("prefill")
                            .to_string(),
                        elapsed_ms: s.get("elapsed_ms").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        ttft_ms: s.get("ttft_ms").and_then(|v| v.as_f64()),
                        live_tps: s.get("live_tps").and_then(|v| v.as_f64()),
                        completion_tokens: s
                            .get("completion_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        prompt_tokens: s.get("prompt_tokens").and_then(|v| v.as_u64()),
                        cached_tokens: s.get("cached_tokens").and_then(|v| v.as_u64()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let recent_requests: Vec<RecentRequestRow> = obj
        .get("recent_requests")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    Some(RecentRequestRow {
                        id: r.get("id")?.as_u64()?,
                        time_str: format_unix_time(r.get("ts").and_then(|v| v.as_f64()).unwrap_or(0.0)),
                        model: r.get("model")?.as_str()?.to_string(),
                        node: r
                            .get("node")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string(),
                        tier: r
                            .get("tier")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string),
                        ttft_ms: r.get("ttft_ms").and_then(|v| v.as_f64()),
                        duration_ms: r.get("duration_ms").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        tps: r.get("tps").and_then(|v| v.as_f64()),
                        completion_tokens: r
                            .get("completion_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        cache_hit_pct: r.get("cache_hit_pct").and_then(|v| v.as_f64()),
                        status: r.get("status").and_then(|v| v.as_u64()).unwrap_or(200) as u16,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut placement_counts: HashMap<String, usize> = HashMap::new();
    for m in &view.models {
        *placement_counts.entry(m.name.clone()).or_insert(0) += 1;
    }

    let tmodels = obj.get("models").and_then(|v| v.as_object());
    for m in &mut view.models {
        let single_placement = placement_counts.get(&m.name).copied().unwrap_or(1) == 1;
        let matching_streams: Vec<&ActiveStreamRow> = active_streams
            .iter()
            .filter(|s| {
                s.model == m.name
                    && (s.node == m.host || s.node == "unknown" || single_placement)
            })
            .collect();

        let idle_seconds = m.telemetry.idle_seconds;
        let eviction_remaining_s = m.telemetry.eviction_remaining_s;
        let eng_avg = m.telemetry.engine_avg_tps;
        let eng_cache = m.telemetry.engine_cache_pct;
        let eng_reqs = m.telemetry.requests;
        let eng_tokens = m.telemetry.completion_tokens;

        if let Some(tm) = tmodels.and_then(|map| map.get(&m.name)) {
            let mut by_node = Vec::new();
            if let Some(nmap) = tm.get("nodes").and_then(|v| v.as_object()) {
                for (nkey, nv) in nmap {
                    by_node.push(NodeStatsRow {
                        node: nkey.clone(),
                        requests: nv.get("requests").and_then(|v| v.as_u64()).unwrap_or(0),
                        avg_tps: nv.get("avg_tps").and_then(|v| v.as_f64()),
                        max_tps: nv.get("max_tps").and_then(|v| v.as_f64()),
                        last_tps: nv.get("last_tps").and_then(|v| v.as_f64()),
                        ttft_p50_ms: nv.get("ttft_p50_ms").and_then(|v| v.as_f64()),
                        completion_tokens: nv
                            .get("completion_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                    });
                }
            }
            by_node.sort_by(|a, b| {
                b.max_tps
                    .unwrap_or(0.0)
                    .partial_cmp(&a.max_tps.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.requests.cmp(&a.requests))
                    .then_with(|| a.node.cmp(&b.node))
            });

            let stream_live_sum: f64 = matching_streams.iter().filter_map(|s| s.live_tps).sum();
            let stream_live_any = matching_streams.iter().any(|s| s.live_tps.is_some());
            let active_streams_cnt = if !matching_streams.is_empty() {
                matching_streams.len() as u64
            } else {
                0
            };
            let phase = if matching_streams.iter().any(|s| s.phase == "streaming") {
                Some("streaming".to_string())
            } else if !matching_streams.is_empty() {
                Some("prefill".to_string())
            } else {
                None
            };

            let node_avg = by_node
                .iter()
                .find(|n| n.node == m.host)
                .and_then(|n| n.avg_tps);
            let router_avg = node_avg.or_else(|| tm.get("avg_tps").and_then(|v| v.as_f64()));
            let router_reqs = tm.get("requests").and_then(|v| v.as_u64()).unwrap_or(0);
            let router_tokens = tm
                .get("completion_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let router_cache = tm.get("cache_hit_pct").and_then(|v| v.as_f64());
            let cache_hit_pct = match router_cache {
                Some(c) if c > 0.0 => Some(c),
                _ => eng_cache.or(router_cache),
            };

            m.telemetry = ModelTelemetry {
                active_streams: active_streams_cnt,
                phase,
                live_tps: if stream_live_any {
                    Some((stream_live_sum * 10.0).round() / 10.0)
                } else if single_placement {
                    tm.get("live_tps").and_then(|v| v.as_f64())
                } else {
                    None
                },
                avg_tps: router_avg.or(eng_avg),
                max_tps: tm.get("max_tps").and_then(|v| v.as_f64()),
                max_tps_node: tm
                    .get("max_tps_node")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
                ttft_p50_ms: tm.get("ttft_p50_ms").and_then(|v| v.as_f64()),
                ttft_p95_ms: tm.get("ttft_p95_ms").and_then(|v| v.as_f64()),
                cache_hit_pct,
                requests: if router_reqs > 0 { router_reqs } else { eng_reqs },
                completion_tokens: if router_tokens > 0 {
                    router_tokens
                } else {
                    eng_tokens
                },
                idle_seconds,
                eviction_remaining_s,
                tps_history: tm
                    .get("tps_history")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|v| v.as_u64()).collect())
                    .unwrap_or_default(),
                by_node,
                engine_avg_tps: eng_avg,
                engine_cache_pct: eng_cache,
            };
        } else if !matching_streams.is_empty() {
            let stream_live_sum: f64 = matching_streams.iter().filter_map(|s| s.live_tps).sum();
            m.telemetry.active_streams = matching_streams.len() as u64;
            m.telemetry.live_tps = if matching_streams.iter().any(|s| s.live_tps.is_some()) {
                Some((stream_live_sum * 10.0).round() / 10.0)
            } else {
                None
            };
            m.telemetry.phase = if matching_streams.iter().any(|s| s.phase == "streaming") {
                Some("streaming".to_string())
            } else {
                Some("prefill".to_string())
            };
        } else {
            m.telemetry.active_streams = 0;
            m.telemetry.live_tps = None;
            m.telemetry.phase = None;
        }
    }

    for b in &mut view.backends {
        let b_streams: Vec<&ActiveStreamRow> = active_streams
            .iter()
            .filter(|s| {
                s.node == b.host
                    || view.models.iter().any(|m| {
                        m.name == s.model
                            && m.host == b.host
                            && m.backend == b.backend
                            && s.node == "unknown"
                    })
            })
            .collect();
        b.live_tps = ((b_streams.iter().filter_map(|s| s.live_tps).sum::<f64>()) * 10.0).round() / 10.0;
        b.active_requests = b.active_requests.max(b_streams.len() as u64);
    }

    view.telemetry = TelemetrySummary {
        active_count,
        cluster_live_tps,
        cluster_tps_history,
        cluster_tps_history_5m,
        cluster_5m_min_tps,
        cluster_5m_max_tps,
        cluster_avg_prefill_tps,
        total_tokens_served,
        active_streams,
        recent_requests,
    };
}

fn format_unix_time(ts: f64) -> String {
    if ts <= 0.0 {
        return "--:--:--".to_string();
    }
    let secs = ts.floor() as i64;
    let nanos = ((ts - ts.floor()) * 1_000_000_000.0).max(0.0) as u32;
    DateTime::from_timestamp(secs, nanos)
        .map(|dt| dt.with_timezone(&Local).format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "--:--:--".to_string())
}

fn backends_len_from(map: &HashMap<String, BackendRow>) -> usize {
    map.len()
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostBackendEndpoint {
    pub name: String,
    pub control_url: String,
    pub gateway_url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostProfile {
    pub host: String,
    pub os: String,
    pub chip: Option<String>,
    pub memory_gb: f64,
    pub ceiling_gb: Option<f64>,
    pub bandwidth_gbps: Option<f64>,
    pub bandwidth_is_fallback: bool,
    pub bandwidth_source: String,
    pub backends: Vec<HostBackendEndpoint>,
}

impl HostProfile {
    pub fn to_fit_spec(&self) -> crate::fit::HostHardwareSpec {
        crate::fit::HostHardwareSpec {
            name: self.host.clone(),
            os: self.os.clone(),
            chip: self.chip.clone(),
            gpu: None,
            gpu_vram_gb: None,
            cpu_cores: None,
            memory_gb: self.memory_gb,
            ceiling_gb: self.ceiling_gb,
            memory_bandwidth_gbps: if self.bandwidth_is_fallback {
                None
            } else {
                self.bandwidth_gbps
            },
            hardware_profile: None,
            backends: self.backends.iter().map(|b| b.name.clone()).collect(),
            unified_memory: (self.os.eq_ignore_ascii_case("macos")).then_some(true),
            gpu_backend: None,
        }
    }
}

pub type LlmfitHardwareFile = crate::fit::LoadedProfile;

pub fn llmfit_data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("LLMFIT_DATA_DIR") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit.trim());
        }
    }
    if let Some(dir) = dirs::data_dir() {
        let candidate = dir.join("llmfit");
        if candidate.exists() {
            return candidate;
        }
    }
    let mac = proc::home_dir()
        .join("Library")
        .join("Application Support")
        .join("llmfit");
    if mac.exists() {
        return mac;
    }
    proc::home_dir().join(".local").join("share").join("llmfit")
}

fn parse_hardware_profile_compat(text: &str) -> Option<crate::fit::HardwareProfile> {
    if let Ok(p) = crate::fit::HardwareProfile::parse(text) {
        if p.validate().is_ok() {
            return Some(p);
        }
    }
    let mut doc: Value = serde_json::from_str(text).ok()?;
    let obj = doc.as_object_mut()?;
    obj.entry("schema_version".to_string())
        .or_insert_with(|| Value::from(1));
    let unified_guess = obj
        .get("match")
        .and_then(|m| m.get("gpu_name_contains"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.to_ascii_lowercase().contains("apple"));
    if let Some(hw) = obj.get_mut("hardware").and_then(|v| v.as_object_mut()) {
        hw.entry("unified_memory".to_string())
            .or_insert_with(|| Value::from(unified_guess));
    }
    let normalized = serde_json::to_string(&doc).ok()?;
    let p = crate::fit::HardwareProfile::parse(&normalized).ok()?;
    p.validate().ok()?;
    Some(p)
}

fn load_profiles_from_dir(hw_dir: &Path) -> Vec<crate::fit::LoadedProfile> {
    let Ok(entries) = std::fs::read_dir(hw_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Some(profile) = parse_hardware_profile_compat(&text) {
                out.push(crate::fit::LoadedProfile {
                    profile,
                    origin: llmfit_core::hwprofile::ProfileOrigin::File(path),
                });
            }
        }
    }
    out.sort_by(|a, b| a.profile.name.cmp(&b.profile.name));
    out
}

pub fn load_llmfit_hardware_profiles(dir: Option<&Path>) -> Vec<LlmfitHardwareFile> {
    if let Some(hw_dir) = dir {
        return load_profiles_from_dir(hw_dir);
    }
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("LLMFIT_DATA_DIR") {
        if !explicit.trim().is_empty() {
            out.extend(load_profiles_from_dir(
                &PathBuf::from(explicit.trim()).join("hardware"),
            ));
        }
    }
    out.extend(crate::fit::hardware_profile_catalog().profiles);
    out
}

pub fn build_host_profiles(
    site: Option<&Site>,
    view: &ViewState,
    hw_profiles: &[LlmfitHardwareFile],
) -> Vec<HostProfile> {
    let mut out = Vec::new();
    if let Some(site) = site {
        if let Some(hosts_map) = site.hosts_map() {
            for (hk, hv) in hosts_map {
                let Some(host_name) = hk.as_str() else {
                    continue;
                };
                let Some(hmap) = hv.as_mapping() else {
                    continue;
                };
                let node = view.nodes.iter().find(|n| n.host == host_name);
                let mut spec = crate::fit::host_spec_from_site(site, host_name)
                    .unwrap_or_else(|| crate::fit::HostHardwareSpec {
                        name: host_name.to_string(),
                        os: std::env::consts::OS.to_string(),
                        chip: None,
                        gpu: None,
                        gpu_vram_gb: None,
                        cpu_cores: None,
                        memory_gb: 32.0,
                        ceiling_gb: None,
                        memory_bandwidth_gbps: None,
                        hardware_profile: None,
                        backends: Vec::new(),
                        unified_memory: None,
                        gpu_backend: None,
                    });
                if spec.chip.is_none() {
                    spec.chip = node.and_then(|n| n.chip.clone().or_else(|| n.gpu_name.clone()));
                }
                if spec.memory_gb <= 0.0 {
                    spec.memory_gb = node.and_then(|n| n.mem_total_gb).unwrap_or(32.0);
                }

                let explicit_fb = hmap
                    .get(YamlValue::from("bandwidth_is_fallback"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let bw = crate::fit::resolve_host_bandwidth_with_profiles(&spec, hw_profiles);
                let bandwidth_is_fallback =
                    explicit_fb || crate::fit::check_bandwidth_gate(&bw).is_err();
                let bandwidth_source = bw.summary();

                let mut backends = Vec::new();
                if let Some(bmap) = hmap.get(YamlValue::from("backend")).and_then(|v| v.as_mapping())
                {
                    for (bk, bv) in bmap {
                        let Some(bname) = bk.as_str() else { continue };
                        let Some(bmap_inner) = bv.as_mapping() else {
                            continue;
                        };
                        let gw = bmap_inner
                            .get(YamlValue::from("gateway_url"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let ctl = bmap_inner
                            .get(YamlValue::from("control_url"))
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| gw.strip_suffix("/v1").unwrap_or(&gw).to_string());
                        backends.push(HostBackendEndpoint {
                            name: bname.to_string(),
                            control_url: ctl,
                            gateway_url: gw,
                        });
                    }
                }

                out.push(HostProfile {
                    host: host_name.to_string(),
                    ceiling_gb: spec
                        .gpu_vram_gb
                        .map(|_| spec.effective_ceiling_gb())
                        .or(spec.ceiling_gb),
                    os: spec.os,
                    chip: spec.chip,
                    memory_gb: spec.memory_gb,
                    bandwidth_gbps: bw.gbps,
                    bandwidth_is_fallback,
                    bandwidth_source,
                    backends,
                });
            }
        }
    }

    if out.is_empty() {
        let mut by_host: HashMap<String, Vec<HostBackendEndpoint>> = HashMap::new();
        for b in &view.backends {
            by_host
                .entry(b.host.clone())
                .or_default()
                .push(HostBackendEndpoint {
                    name: b.backend.clone(),
                    control_url: String::new(),
                    gateway_url: String::new(),
                });
        }
        let mut names: Vec<String> = view.nodes.iter().map(|n| n.host.clone()).collect();
        for k in by_host.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
        if names.is_empty() {
            names.push("local".to_string());
        }
        for host_name in names {
            let node = view.nodes.iter().find(|n| n.host == host_name);
            let chip = node.and_then(|n| n.chip.clone().or_else(|| n.gpu_name.clone()));
            let os = node
                .map(|n| n.os.clone())
                .unwrap_or_else(|| std::env::consts::OS.to_string());
            let mem = node
                .and_then(|n| n.mem_total_gb)
                .filter(|&m| m > 0.0)
                .unwrap_or(64.0);
            let backends = by_host.remove(&host_name).unwrap_or_default();
            let spec = crate::fit::HostHardwareSpec {
                name: host_name.clone(),
                os: os.clone(),
                chip: chip.clone(),
                gpu: None,
                gpu_vram_gb: None,
                cpu_cores: None,
                memory_gb: mem,
                ceiling_gb: None,
                memory_bandwidth_gbps: None,
                hardware_profile: None,
                backends: backends.iter().map(|b| b.name.clone()).collect(),
                unified_memory: (os.eq_ignore_ascii_case("macos")).then_some(true),
                gpu_backend: None,
            };
            let bw = crate::fit::resolve_host_bandwidth_with_profiles(&spec, hw_profiles);
            let bandwidth_is_fallback = crate::fit::check_bandwidth_gate(&bw).is_err();
            let bandwidth_source = bw.summary();
            out.push(HostProfile {
                host: host_name.clone(),
                os,
                chip,
                memory_gb: mem,
                ceiling_gb: None,
                bandwidth_gbps: bw.gbps,
                bandwidth_is_fallback,
                bandwidth_source,
                backends,
            });
        }
    }

    out
}

pub fn yaml_from_view(view: &ViewState) -> YamlValue {
    let mut root = Mapping::new();
    root.insert(YamlValue::from("version"), YamlValue::from(2));
    root.insert(YamlValue::from("name"), YamlValue::from("cluster"));

    let mut hosts = Mapping::new();
    for b in &view.backends {
        let host_entry = hosts
            .entry(YamlValue::from(b.host.as_str()))
            .or_insert_with(|| {
                let mut hm = Mapping::new();
                let node = view.nodes.iter().find(|n| n.host == b.host);
                hm.insert(
                    YamlValue::from("os"),
                    YamlValue::from(
                        node.map(|n| n.os.as_str())
                            .unwrap_or(std::env::consts::OS),
                    ),
                );
                let mem = node
                    .and_then(|n| n.mem_total_gb)
                    .or(b.max_gb)
                    .filter(|&m| m > 0.0)
                    .unwrap_or(64.0);
                hm.insert(YamlValue::from("memory_gb"), YamlValue::from(mem));
                hm.insert(YamlValue::from("backend"), YamlValue::Mapping(Mapping::new()));
                YamlValue::Mapping(hm)
            });
        if let Some(hm) = host_entry.as_mapping_mut() {
            if let Some(bmap) = hm
                .get_mut(YamlValue::from("backend"))
                .and_then(|v| v.as_mapping_mut())
            {
                let mut bm = Mapping::new();
                bm.insert(
                    YamlValue::from("gateway_url"),
                    YamlValue::from("http://127.0.0.1:8000/v1"),
                );
                bmap.insert(YamlValue::from(b.backend.as_str()), YamlValue::Mapping(bm));
            }
        }
    }
    if hosts.is_empty() {
        let mut hm = Mapping::new();
        hm.insert(YamlValue::from("os"), YamlValue::from(std::env::consts::OS));
        hm.insert(YamlValue::from("memory_gb"), YamlValue::from(64.0));
        let mut bmap = Mapping::new();
        let mut bm = Mapping::new();
        bm.insert(
            YamlValue::from("gateway_url"),
            YamlValue::from("http://127.0.0.1:8000/v1"),
        );
        bmap.insert(YamlValue::from("omlx"), YamlValue::Mapping(bm));
        hm.insert(YamlValue::from("backend"), YamlValue::Mapping(bmap));
        hosts.insert(YamlValue::from("local"), YamlValue::Mapping(hm));
    }
    root.insert(YamlValue::from("hosts"), YamlValue::Mapping(hosts));

    let mut models = Mapping::new();
    for m in &view.models {
        let entry = models
            .entry(YamlValue::from(m.name.as_str()))
            .or_insert_with(|| {
                let mut mm = Mapping::new();
                mm.insert(
                    YamlValue::from("memory_gb"),
                    YamlValue::from(m.memory_gb.unwrap_or(8.0)),
                );
                if m.backend == "cloud" {
                    mm.insert(YamlValue::from("cloud"), YamlValue::Bool(true));
                    let mut cp = Mapping::new();
                    cp.insert(YamlValue::from("model"), YamlValue::from(m.model_id.as_str()));
                    cp.insert(
                        YamlValue::from("api_base"),
                        YamlValue::from("https://api.openai.com/v1"),
                    );
                    mm.insert(YamlValue::from("cloud_params"), YamlValue::Mapping(cp));
                } else {
                    mm.insert(
                        YamlValue::from("placements"),
                        YamlValue::Sequence(Vec::new()),
                    );
                }
                YamlValue::Mapping(mm)
            });
        if m.backend != "cloud" {
            if let Some(seq) = entry
                .as_mapping_mut()
                .and_then(|mm| mm.get_mut(YamlValue::from("placements")))
                .and_then(|v| v.as_sequence_mut())
            {
                let mut pm = Mapping::new();
                pm.insert(YamlValue::from("host"), YamlValue::from(m.host.as_str()));
                pm.insert(YamlValue::from("backend"), YamlValue::from(m.backend.as_str()));
                pm.insert(
                    YamlValue::from("model_id"),
                    YamlValue::from(m.model_id.as_str()),
                );
                seq.push(YamlValue::Mapping(pm));
            }
        }
    }
    root.insert(YamlValue::from("models"), YamlValue::Mapping(models));

    let mut tiers = Mapping::new();
    tiers.insert(YamlValue::from("fast"), YamlValue::Sequence(Vec::new()));
    tiers.insert(YamlValue::from("mid"), YamlValue::Sequence(Vec::new()));
    tiers.insert(YamlValue::from("heavy"), YamlValue::Sequence(Vec::new()));

    let mut policy = Mapping::new();
    policy.insert(
        YamlValue::from("idle_minutes"),
        YamlValue::from(view.idle_minutes.round().max(1.0) as i64),
    );
    policy.insert(
        YamlValue::from("headroom_gb"),
        YamlValue::from(view.headroom_gb.round().max(0.0) as i64),
    );

    let mut routing = Mapping::new();
    routing.insert(YamlValue::from("tiers"), YamlValue::Mapping(tiers));
    routing.insert(YamlValue::from("policy"), YamlValue::Mapping(policy));
    root.insert(YamlValue::from("routing"), YamlValue::Mapping(routing));

    YamlValue::Mapping(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inventory_browser_preserves_discrete_gpu_budget() {
        let hosts = serde_yaml_ng::to_value(json!({
            "hosts": {"worker": {"os": "linux", "memory_gb": 128, "gpu_vram_gb": 12}}
        })).unwrap();
        let site = Site::from_value("test", hosts).unwrap();
        let view = summarize(&json!({}), &json!({}));
        let profiles = build_host_profiles(Some(&site), &view, &[]);
        assert_eq!(profiles[0].to_fit_spec().effective_ceiling_gb(), 12.0);
        assert_eq!(profiles[0].memory_gb, 128.0);
    }

    #[test]
    fn summarize_prefers_controller_fleet_truth_without_router_health() {
        let ctl = json!({
            "local_only": true,
            "decisioning": "up",
            "backends": {},
            "models": {}
        });
        let view = summarize(&ctl, &json!({}));
        assert!(view.local_only);
        assert_eq!(view.summary.decisioning, "up");
    }

    #[test]
    fn summarize_keeps_router_health_when_present() {
        let ctl = json!({"local_only": false, "decisioning": "heuristic"});
        let health = json!({"local_only": true, "decisioning": "down"});
        let view = summarize(&ctl, &health);
        assert!(view.local_only);
        assert_eq!(view.summary.decisioning, "down");
    }
}
