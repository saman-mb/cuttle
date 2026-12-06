use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct BackendRow {
    pub key: String,
    pub host: String,
    pub backend: String,
    pub state_word: String,
    pub loaded_gb: f64,
    pub used_gb: Option<f64>,
    pub max_gb: Option<f64>,
    pub active_requests: u64,
    pub loaded_models: Vec<String>,
    pub pid: Option<u64>,
    pub error: Option<String>,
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
    pub error: Option<String>,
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
    let mut backends = Vec::new();
    let mut backend_lookup: HashMap<String, BackendRow> = HashMap::new();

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
            let row = BackendRow {
                key: key.clone(),
                host,
                backend,
                state_word: word,
                loaded_gb,
                used_gb: entry.get("used_gb").and_then(|v| v.as_f64()),
                max_gb: entry.get("max_gb").and_then(|v| v.as_f64()),
                active_requests: entry
                    .get("active_requests")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                loaded_models,
                pid: entry.get("pid").and_then(|v| v.as_u64()),
                error: entry
                    .get("error")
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
                    backend_state: "cloud".to_string(),
                    model_id: name.clone(),
                    manual: false,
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
        .unwrap_or("heuristic")
        .to_string();

    let error = controller_state
        .get("error")
        .filter(|v| !v.is_null())
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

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
        error,
    }
}

fn backends_len_from(map: &HashMap<String, BackendRow>) -> usize {
    map.len()
}
