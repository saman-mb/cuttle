use serde_yaml_ng::{Mapping, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::nodes::match_hosts;
use crate::proc::home_dir;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct SiteError(pub String);

#[derive(Debug, Clone)]
pub struct Site {
    pub path: PathBuf,
    pub raw: Value,
}

impl Site {
    pub fn from_value(path: impl Into<PathBuf>, raw: Value) -> Result<Self, SiteError> {
        if !raw.is_mapping() {
            return Err(SiteError("site file must be a YAML mapping".into()));
        }
        Ok(Self {
            path: path.into(),
            raw,
        })
    }

    pub fn root(&self) -> Option<&Mapping> {
        self.raw.as_mapping()
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.root()?.get(Value::from(key))
    }

    pub fn hosts_map(&self) -> Option<&Mapping> {
        self.get("hosts")?.as_mapping()
    }

    pub fn models_map(&self) -> Option<&Mapping> {
        self.get("models")?.as_mapping()
    }

    pub fn routing_map(&self) -> Option<&Mapping> {
        self.get("routing")?.as_mapping()
    }

    pub fn gateway_map(&self) -> Option<&Mapping> {
        self.get("gateway")?.as_mapping()
    }

    pub fn placements(&self, model: &str) -> Vec<&Mapping> {
        let Some(models) = self.models_map() else {
            return Vec::new();
        };
        let Some(m) = models.get(Value::from(model)).and_then(|v| v.as_mapping()) else {
            return Vec::new();
        };
        let Some(seq) = m.get(Value::from("placements")).and_then(|v| v.as_sequence()) else {
            return Vec::new();
        };
        seq.iter().filter_map(|v| v.as_mapping()).collect()
    }

    pub fn host_backend(&self, host: &str, backend: &str) -> Option<&Mapping> {
        self.hosts_map()?
            .get(Value::from(host))?
            .as_mapping()?
            .get(Value::from("backend"))?
            .as_mapping()?
            .get(Value::from(backend))?
            .as_mapping()
    }
}

pub fn load_site(path: impl AsRef<Path>) -> Result<Site, SiteError> {
    let p = path.as_ref();
    if !p.exists() {
        return Err(SiteError(format!("site file not found: {}", p.display())));
    }
    let text = fs::read_to_string(p)
        .map_err(|e| SiteError(format!("cannot read {}: {e}", p.display())))?;
    let raw: Value = serde_yaml_ng::from_str(&text)
        .map_err(|e| SiteError(format!("YAML parse error: {e}")))?;
    Site::from_value(p, raw)
}

fn get_str<'a>(map: &'a Mapping, key: &str) -> Option<&'a str> {
    map.get(Value::from(key)).and_then(|v| v.as_str())
}

fn get_f64(map: &Mapping, key: &str) -> Option<f64> {
    map.get(Value::from(key)).and_then(|v| v.as_f64())
}

/// Issue #143: capacity knobs (`context`, `max_parallel`, `slots`) must be
/// positive integers wherever they can be declared. A non-positive value
/// silently starves the scheduler or the engine, so reject it at validation
/// instead of clamping downstream.
fn check_positive_int(map: &Mapping, path: &str, key: &str, errors: &mut Vec<String>) {
    let Some(val) = map.get(Value::from(key)) else {
        return;
    };
    match val.as_i64() {
        Some(n) if n > 0 => {}
        Some(_) => errors.push(format!("{path}.{key}: must be > 0")),
        None => errors.push(format!("{path}.{key}: must be an integer > 0")),
    }
}


fn format_num(v: f64) -> String {
    if (v.fract()).abs() < 1e-9 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

pub fn validate_site(site: &Site) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(root) = site.root() else {
        errors.push("<root>: site file must be a YAML mapping".into());
        return errors;
    };

    // Required top-level keys
    for req in ["version", "hosts", "models", "routing"] {
        if !root.contains_key(Value::from(req)) {
            errors.push(format!("<root>: '{req}' is a required property"));
        }
    }

    if !site.raw["routing"]["active_mode"].is_null() || !site.raw["routing"]["modes"]["swarm"].is_null() {
        let cfg = crate::router::routing_config(site);
        if let Some(err) = cfg["mode_error"].as_str() {
            errors.push(format!("routing.active_mode: {err}"));
        }
    }
    if let Some(ver) = root.get(Value::from("version")) {
        let ok = ver.as_i64().is_some_and(|n| n == 1 || n == 2)
            || ver.as_u64().is_some_and(|n| n == 1 || n == 2);
        if !ok {
            errors.push("version: must be 1 or 2".into());
        }
    }

    if let Some(name) = root.get(Value::from("name")) {
        if !name.is_string() {
            errors.push("name: must be a string".into());
        }
    }

    if let Some(dec_val) = root.get(Value::from("decisioning")) {
        match dec_val.as_mapping() {
            None => errors.push("decisioning: must be an object".into()),
            Some(dec) => {
                match get_str(dec, "model") {
                    Some(s) if !s.is_empty() => {}
                    _ => errors.push("decisioning: 'model' is required and must be non-empty".into()),
                }
                match get_str(dec, "base_url") {
                    Some(s) if !s.is_empty() => {}
                    _ => errors.push("decisioning: 'base_url' is required and must be non-empty".into()),
                }
                if get_str(dec,"base_url").is_some_and(|url|!crate::render::host_is_local(url)){
                    errors.push("decisioning.base_url must be local".into());
                }
                if let Some(method) = dec.get(Value::from("method")) {
                    if !matches!(method.as_str(), Some("structured" | "heuristic" | "decisions")) {
                        errors.push("decisioning.method: must be 'structured', 'decisions' or 'heuristic'".into());
                    }
                }
            }
        }
    }

    if let Some(cls_val) = root.get(Value::from("classifier")) {
        match cls_val.as_mapping() {
            None => errors.push("classifier: must be an object".into()),
            Some(cls) => {
                if get_str(cls, "provider").is_none() {
                    errors.push("classifier: 'provider' is required".into());
                }
                if get_str(cls, "id").is_none() {
                    errors.push("classifier: 'id' is required".into());
                }
            }
        }
    }

    if let Some(gw_val) = root.get(Value::from("gateway")) {
        if !gw_val.is_mapping() {
            errors.push("gateway: must be an object".into());
        } else if gw_val.get("local_only").is_some_and(|v| !v.is_bool()) {
            errors.push("gateway.local_only: invalid obsolete option".into());
        }
    }

    // hosts
    let hosts_map = match root.get(Value::from("hosts")) {
        Some(v) => match v.as_mapping() {
            Some(m) => Some(m),
            None => {
                errors.push("hosts: must be an object".into());
                None
            }
        },
        None => None,
    };

    if let Some(hosts) = hosts_map {
        for (h_key, h_val) in hosts {
            let h_name = h_key.as_str().unwrap_or("<non-string>");
            let Some(h_map) = h_val.as_mapping() else {
                errors.push(format!("hosts.{h_name}: must be an object"));
                continue;
            };
            if get_str(h_map, "os").is_none() {
                errors.push(format!("hosts.{h_name}: 'os' is required"));
            }
            match get_f64(h_map, "memory_gb") {
                Some(m) if m > 0.0 => {}
                Some(_) => errors.push(format!("hosts.{h_name}.memory_gb: must be > 0")),
                None => errors.push(format!("hosts.{h_name}: 'memory_gb' is required")),
            }
            if let Some(c_val) = h_map.get(Value::from("ceiling_gb")) {
                match c_val.as_f64() {
                    Some(c) if c > 0.0 => {}
                    _ => errors.push(format!("hosts.{h_name}.ceiling_gb: must be > 0")),
                }
            }
            if let Some(bw_val) = h_map.get(Value::from("memory_bandwidth_gbps")) {
                match bw_val.as_f64() {
                    Some(bw) if bw.is_finite() && bw > 0.0 => {}
                    _ => errors.push(format!(
                        "hosts.{h_name}.memory_bandwidth_gbps: must be a finite number > 0"
                    )),
                }
            }
            for str_field in ["hardware_profile", "chip", "gpu"] {
                if let Some(val) = h_map.get(Value::from(str_field)) {
                    match val.as_str() {
                        Some(s) if !s.trim().is_empty() => {}
                        _ => errors.push(format!(
                            "hosts.{h_name}.{str_field}: must be a non-empty string"
                        )),
                    }
                }
            }
            if let Some(um_val) = h_map.get(Value::from("unified_memory")) {
                if !um_val.is_bool() {
                    errors.push(format!("hosts.{h_name}.unified_memory: must be a boolean"));
                }
            }
            if let Some(labels) = h_map.get(Value::from("labels")) {
                match labels.as_mapping() {
                    None => errors.push(format!("hosts.{h_name}.labels: must be an object")),
                    Some(lm) => {
                        for (lk, lv) in lm {
                            if !lv.is_string() {
                                let lks = lk.as_str().unwrap_or("?");
                                errors.push(format!("hosts.{h_name}.labels.{lks}: must be a string"));
                            }
                        }
                    }
                }
            }
            match h_map.get(Value::from("backend")).and_then(|v| v.as_mapping()) {
                None => errors.push(format!("hosts.{h_name}: 'backend' mapping is required")),
                Some(backends)
                    if backends.is_empty() && get_str(h_map, "agent_url").is_none() =>
                {
                    errors.push(format!("hosts.{h_name}.backend: must have at least one backend"));
                }
                Some(backends) => {
                    for (b_key, b_val) in backends {
                        let b_name = b_key.as_str().unwrap_or("?");
                        let Some(b_map) = b_val.as_mapping() else {
                            errors.push(format!("hosts.{h_name}.backend.{b_name}: must be an object"));
                            continue;
                        };
                        for key in ["gateway_url","control_url"] {
                        if get_str(b_map,key).is_some_and(|url| !crate::render::host_is_local(url)) {
                            errors.push(format!("hosts.{h_name}.backend.{b_name}.{key}: use a local endpoint"));
                        }
                    }
                    if get_str(b_map, "gateway_url").is_none() {
                            errors.push(format!(
                                "hosts.{h_name}.backend.{b_name}: 'gateway_url' is required"
                            ));
                        }
                    for key in ["context", "max_parallel", "slots"] {
                        check_positive_int(
                            b_map,
                            &format!("hosts.{h_name}.backend.{b_name}"),
                            key,
                            &mut errors,
                        );
                    }
                }
                }
            }
        }
    }

    // models
    let models_map = match root.get(Value::from("models")) {
        Some(v) => match v.as_mapping() {
            Some(m) if m.is_empty() => {
                errors.push("models: must have at least one model".into());
                None
            }
            Some(m) => Some(m),
            None => {
                errors.push("models: must be an object".into());
                None
            }
        },
        None => None,
    };

    if let Some(models) = models_map {
        for (m_key, m_val) in models {
            let m_name = m_key.as_str().unwrap_or("?");
            let Some(m_map) = m_val.as_mapping() else {
                errors.push(format!("models.{m_name}: must be an object"));
                continue;
            };
            if let Some(mem_val) = m_map.get(Value::from("memory_gb")) {
                match mem_val.as_f64() {
                    Some(x) if x > 0.0 => {}
                    _ => errors.push(format!("models.{m_name}.memory_gb: must be > 0")),
                }
            }
            for key in ["context", "max_parallel", "slots"] {
                check_positive_int(m_map, &format!("models.{m_name}"), key, &mut errors);
            }
            for flag_key in ["warm_standby", "standby"] {
                if let Some(flag_val) = m_map.get(Value::from(flag_key)) {
                    if !flag_val.is_bool() {
                        errors.push(format!("models.{m_name}.{flag_key}: must be a boolean"));
                    }
                }
            }
            if m_map.contains_key("cloud") || m_map.contains_key("cloud_params") { errors.push(format!("models.{m_name}: unsupported provider configuration, use a local placement")); }
            if let Some(p_val) = m_map.get(Value::from("placements")) {
                match p_val.as_sequence() {
                    None => errors.push(format!("models.{m_name}.placements: must be an array")),
                    Some(seq) => {
                        for (i, item) in seq.iter().enumerate() {
                            let where_str = format!("models.{m_name}.placements[{i}]");
                            let Some(pmap) = item.as_mapping() else {
                                errors.push(format!("{where_str}: must be an object"));
                                continue;
                            };
                            if get_str(pmap, "backend").is_none() {
                                errors.push(format!("{where_str}: 'backend' is required"));
                            }
                            if get_str(pmap, "model_id").is_none() {
                                errors.push(format!("{where_str}: 'model_id' is required"));
                            }
                            for key in ["context", "max_parallel", "slots"] {
                                check_positive_int(pmap, &where_str, key, &mut errors);
                            }
                            if let Some(sel) = pmap.get(Value::from("select")) {
                                if !sel.is_mapping() {
                                    errors.push(format!("{where_str}.select: must be an object"));
                                }
                            } else if get_str(pmap, "host").is_none() {
                                errors.push(format!("{where_str}: 'host' is required when 'select' is absent"));
                            }
                        }
                    }
                }
            }
        }
    }

    // routing structural check
    let routing_map = match root.get(Value::from("routing")) {
        Some(v) => match v.as_mapping() {
            Some(m) => {
                if !m.contains_key(Value::from("tiers")) {
                    errors.push("routing: 'tiers' is a required property".into());
                } else if let Some(t) = m.get(Value::from("tiers")).and_then(|v| v.as_mapping()) {
                    for (tk, tv) in t {
                        let tname = tk.as_str().unwrap_or("?");
                        match tv.as_sequence() {
                            None => errors.push(format!("routing.tiers.{tname}: must be an array")),
                            Some(arr) => {
                                for (idx, item) in arr.iter().enumerate() {
                                    if !item.is_string() {
                                        errors.push(format!(
                                            "routing.tiers.{tname}[{idx}]: must be a string"
                                        ));
                                    }
                                }
                            }
                        }
                    }
                } else {
                    errors.push("routing.tiers: must be an object".into());
                }
                if let Some(fb) = m.get(Value::from("fallbacks")) {
                    match fb.as_mapping() {
                        None => errors.push("routing.fallbacks: must be an object".into()),
                        Some(fb_map) => {
                            for (fk, fv) in fb_map {
                                let fname = fk.as_str().unwrap_or("?");
                                match fv.as_sequence() {
                                    None => errors.push(format!("routing.fallbacks.{fname}: must be an array")),
                                    Some(arr) => {
                                        for (idx, item) in arr.iter().enumerate() {
                                            if !item.is_string() {
                                                errors.push(format!(
                                                    "routing.fallbacks.{fname}[{idx}]: must be a string"
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Some(m)
            }
            None => {
                errors.push("routing: must be an object".into());
                None
            }
        },
        None => None,
    };

    if !errors.is_empty() {
        return errors;
    }

    // Semantic checks (matching schema.py lines 217-290)
    let hosts = hosts_map.expect("validated");
    let models = models_map.expect("validated");
    let routing = routing_map.expect("validated");

    for (h_key, h_val) in hosts {
        let host_name = h_key.as_str().unwrap_or("?");
        if let Some(backends) = h_val
            .as_mapping()
            .and_then(|h| h.get(Value::from("backend")))
            .and_then(|b| b.as_mapping())
        {
            for (b_key, b_val) in backends {
                let backend_name = b_key.as_str().unwrap_or("?");
                if let Some(b_map) = b_val.as_mapping() {
                    if get_str(b_map, "kind") == Some("supervised") {
                        let has_cmd = get_str(b_map, "command").is_some_and(|s| !s.is_empty());
                        if !has_cmd {
                            errors.push(format!(
                                "hosts.{host_name}.backend.{backend_name}: supervised backend needs command"
                            ));
                        }
                        let has_port = b_map
                            .get(Value::from("port"))
                            .and_then(|v| v.as_i64())
                            .is_some_and(|p| p > 0);
                        if !has_port {
                            errors.push(format!(
                                "hosts.{host_name}.backend.{backend_name}: supervised backend needs port"
                            ));
                        }
                    }
                }
            }
        }
    }

    for (m_key, m_val) in models {
        let model_name = m_key.as_str().unwrap_or("?");
        let Some(model) = m_val.as_mapping() else {
            continue;
        };
        let Some(placements) = model.get(Value::from("placements")).and_then(|v| v.as_sequence())
        else {
            errors.push(format!(
                "models.{model_name}: model needs placements"
            ));
            continue;
        };
        if placements.is_empty() {
            errors.push(format!(
                "models.{model_name}: model needs placements"
            ));
            continue;
        }
        for (i, p_val) in placements.iter().enumerate() {
            let where_str = format!("models.{model_name}.placements[{i}]");
            let Some(placement) = p_val.as_mapping() else {
                continue;
            };
            let backend = get_str(placement, "backend").unwrap_or("");
            if let Some(select) = placement.get(Value::from("select")).and_then(|v| v.as_mapping()) {
                let matched = match_hosts(site, select);
                if matched.is_empty() {
                    errors.push(format!("{where_str}: no host matches select {select:?}"));
                    continue;
                }
                let has_backend = matched.iter().any(|h| {
                    hosts
                        .get(Value::from(h.as_str()))
                        .and_then(|v| v.as_mapping())
                        .and_then(|m| m.get(Value::from("backend")))
                        .and_then(|b| b.as_mapping())
                        .is_some_and(|bm| bm.contains_key(Value::from(backend)))
                });
                if !has_backend {
                    errors.push(format!(
                        "{where_str}: no host matching select {select:?} has backend '{backend}'"
                    ));
                }
                continue;
            }

            let host = get_str(placement, "host").unwrap_or("");
            let Some(host_map) = hosts.get(Value::from(host)).and_then(|v| v.as_mapping()) else {
                errors.push(format!("{where_str}: unknown host '{host}'"));
                continue;
            };
            let has_backend = host_map
                .get(Value::from("backend"))
                .and_then(|b| b.as_mapping())
                .is_some_and(|bm| bm.contains_key(Value::from(backend)));
            if !has_backend {
                errors.push(format!(
                    "{where_str}: host '{host}' has no backend '{backend}'"
                ));
            }
            if let Some(mem) = get_f64(model, "memory_gb") {
                let ceiling = get_f64(host_map, "ceiling_gb")
                    .or_else(|| get_f64(host_map, "memory_gb"))
                    .unwrap_or(f64::INFINITY);
                if mem > ceiling {
                    errors.push(format!(
                        "{where_str}: model memory {} GB exceeds host '{host}' ceiling {} GB",
                        format_num(mem),
                        format_num(ceiling),
                    ));
                }
            }
            if backend == "llama_swap" && get_str(placement, "model_file").is_none_or(|s| s.is_empty()) {
                errors.push(format!(
                    "{where_str}: llama_swap placement needs model_file"
                ));
            }
        }
    }

    let model_names: HashSet<&str> = models.keys().filter_map(|k| k.as_str()).collect();
    if let Some(tiers) = routing.get(Value::from("tiers")).and_then(|v| v.as_mapping()) {
        for (tk, tv) in tiers {
            let tier = tk.as_str().unwrap_or("?");
            if let Some(chain) = tv.as_sequence() {
                for item in chain {
                    if let Some(name) = item.as_str() {
                        if !model_names.contains(name) {
                            errors.push(format!("routing.tiers.{tier}: unknown model '{name}'"));
                        }
                    }
                }
            }
        }
    }
    if let Some(fallbacks) = routing
        .get(Value::from("fallbacks"))
        .and_then(|v| v.as_mapping())
    {
        for (fk, fv) in fallbacks {
            let name = fk.as_str().unwrap_or("?");
            if !model_names.contains(name) {
                errors.push(format!("routing.fallbacks.{name}: unknown model"));
            }
            if let Some(chain) = fv.as_sequence() {
                for item in chain {
                    if let Some(target) = item.as_str() {
                        if !model_names.contains(target) {
                            errors.push(format!(
                                "routing.fallbacks.{name}: unknown fallback '{target}'"
                            ));
                        }
                    }
                }
            }
        }
    }
    if let Some(pools_val) = routing.get(Value::from("pools")) {
        match pools_val.as_mapping() {
            None => errors.push("routing.pools: must be an object".into()),
            Some(pools) => {
                for (pk, pv) in pools {
                    let pname = pk.as_str().unwrap_or("?");
                    let Some(pmap) = pv.as_mapping() else {
                        errors.push(format!("routing.pools.{pname}: must be an object"));
                        continue;
                    };
                    match pmap.get(Value::from("models")).and_then(|v| v.as_sequence()) {
                        None => errors.push(format!("routing.pools.{pname}.models: must be an array")),
                        Some(seq) if seq.is_empty() => {
                            errors.push(format!("routing.pools.{pname}.models: must not be empty"));
                        }
                        Some(seq) => {
                            for (idx, item) in seq.iter().enumerate() {
                                match item.as_str() {
                                    Some(m) if model_names.contains(m) => {}
                                    Some(m) => errors.push(format!(
                                        "routing.pools.{pname}.models[{idx}]: unknown model '{m}'"
                                    )),
                                    None => errors.push(format!(
                                        "routing.pools.{pname}.models[{idx}]: must be a string"
                                    )),
                                }
                            }
                        }
                    }
                    if let Some(tb) = pmap.get(Value::from("thinking_budget")) {
                        if tb.as_u64().is_none() {
                            errors.push(format!(
                                "routing.pools.{pname}.thinking_budget: must be a non-negative integer"
                            ));
                        }
                    }
                    if let Some(re) = pmap.get(Value::from("reasoning_effort")) {
                        match re.as_str() {
                            Some("none" | "low" | "medium" | "high") => {}
                            _ => errors.push(format!(
                                "routing.pools.{pname}.reasoning_effort: must be one of none, low, medium, high"
                            )),
                        }
                    }
                }
            }
        }
    }
    if let Some(policy) = routing
        .get(Value::from("policy"))
        .and_then(|v| v.as_mapping())
    {
        for key in ["warm_standby", "standby"] {
            let Some(ws) = policy.get(Value::from(key)) else {
                continue;
            };
            if let Some(seq) = ws.as_sequence() {
                for (idx, item) in seq.iter().enumerate() {
                    match item.as_str() {
                        Some(m) if model_names.contains(m) => {}
                        Some(m) => errors.push(format!(
                            "routing.policy.{key}[{idx}]: unknown model '{m}'"
                        )),
                        None => errors.push(format!(
                            "routing.policy.{key}[{idx}]: must be a string"
                        )),
                    }
                }
            } else if let Some(map) = ws.as_mapping() {
                if let Some(budget) = map.get(Value::from("budget_gb")) {
                    match budget.as_f64() {
                        Some(b) if b.is_finite() && b > 0.0 => {}
                        _ => errors.push(format!(
                            "routing.policy.{key}.budget_gb: must be a finite number > 0"
                        )),
                    }
                }
                if let Some(models_val) = map.get(Value::from("models")) {
                    match models_val.as_sequence() {
                        None => errors.push(format!(
                            "routing.policy.{key}.models: must be an array"
                        )),
                        Some(seq) => {
                            for (idx, item) in seq.iter().enumerate() {
                                match item.as_str() {
                                    Some(m) if model_names.contains(m) => {}
                                    Some(m) => errors.push(format!(
                                        "routing.policy.{key}.models[{idx}]: unknown model '{m}'"
                                    )),
                                    None => errors.push(format!(
                                        "routing.policy.{key}.models[{idx}]: must be a string"
                                    )),
                                }
                            }
                        }
                    }
                }
                // Issue #24: the `{model: minutes}` form — a numeric value
                // under a model-name key is a per-model warm-standby window.
                // Non-numeric legacy keys stay ignored (back-compatible).
                for (mk, mv) in map {
                    let mk_name = mk.as_str().unwrap_or("?");
                    if mk_name == "budget_gb" || mk_name == "models" {
                        continue;
                    }
                    let Some(num) = mv.as_f64() else {
                        continue;
                    };
                    if !model_names.contains(mk_name) {
                        errors.push(format!(
                            "routing.policy.{key}.{mk_name}: unknown model"
                        ));
                    }
                    if !num.is_finite() || num <= 0.0 {
                        errors.push(format!(
                            "routing.policy.{key}.{mk_name}: minutes must be a finite number > 0"
                        ));
                    }
                }
            } else {
                errors.push(format!(
                    "routing.policy.{key}: must be an array or object"
                ));
            }
        }
    }

    errors
}

pub fn load_and_validate(path: impl AsRef<Path>) -> Result<Site, SiteError> {
    let site = load_site(path)?;
    let errors = validate_site(&site);
    if !errors.is_empty() {
        return Err(SiteError(errors.join("\n")));
    }
    Ok(site)
}

// ---- gateway master key resolution (issue #22) ----

/// Env var that explicitly overrides the gateway master key.
pub const MASTER_KEY_ENV: &str = "CUTTLE_MASTER_KEY";

/// Where a resolved gateway master key came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterKeySource {
    /// `CUTTLE_MASTER_KEY` environment variable.
    Env,
    /// `~/.cuttle/master.key` file (the canonical non-YAML home).
    File,
    /// Legacy `gateway.master_key` in `cluster.yaml`.
    ClusterYaml,
}

/// `~/.cuttle/master.key` — the canonical file location for the gateway master key.
pub fn master_key_file_path() -> PathBuf {
    home_dir().join(".cuttle").join("master.key")
}

/// Generates a fresh gateway master key matching the `sk-cuttle-*` shape.
pub fn generate_master_key() -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    let mut bytes = [0u8; 24];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    format!("sk-cuttle-{}", URL_SAFE_NO_PAD.encode(bytes))
}

/// Writes the master key to `path`, forcing owner-only 0600 permissions so it
/// never sits world-readable like a checked-in cluster.yaml would.
pub fn write_master_key_file(path: &Path, key: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::File::create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(key.as_bytes())?;
    Ok(())
}

#[derive(Debug, Error)]
#[error(
    "gateway master key not found: set {MASTER_KEY_ENV}, run `cuttle key rotate` to create ~/.cuttle/master.key, or keep using gateway.master_key in cluster.yaml (legacy)"
)]
pub struct MasterKeyNotFoundError;

/// Resolved gateway master key plus where it came from (for doctor-style warnings).
#[derive(Debug, Clone)]
pub struct ResolvedMasterKey {
    pub key: String,
    pub source: MasterKeySource,
}

fn usable_str(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Resolution order for the gateway master key:
/// `CUTTLE_MASTER_KEY` env → `~/.cuttle/master.key` → `gateway.master_key` in
/// `cluster_path` (legacy, kept so existing deployments keep authenticating).
/// Blank values count as missing at every source.
pub fn resolve_master_key(
    cluster_path: Option<&Path>,
) -> Result<ResolvedMasterKey, MasterKeyNotFoundError> {
    if let Some(key) = std::env::var(MASTER_KEY_ENV).ok().and_then(|v| usable_str(&v)) {
        return Ok(ResolvedMasterKey {
            key,
            source: MasterKeySource::Env,
        });
    }
    let file = master_key_file_path();
    if let Ok(text) = fs::read_to_string(&file) {
        if let Some(key) = usable_str(&text) {
            return Ok(ResolvedMasterKey {
                key,
                source: MasterKeySource::File,
            });
        }
    }
    if let Some(path) = cluster_path {
        // Validation errors are the validator's job; an unparseable cluster
        // simply means no legacy key here.
        if let Ok(site) = load_site(path) {
            if let Some(key) = site
                .gateway_map()
                .and_then(|g| g.get(Value::from("master_key")))
                .and_then(|v| v.as_str())
                .and_then(usable_str)
            {
                return Ok(ResolvedMasterKey {
                    key,
                    source: MasterKeySource::ClusterYaml,
                });
            }
        }
    }
    Err(MasterKeyNotFoundError)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site_with_policy(policy_yaml: &str) -> Site {
        let yaml = format!(
            r#"
version: 2
hosts:
  studio:
    os: macos
    memory_gb: 64
    backend:
      llama_swap: {{gateway_url: "http://127.0.0.1:8080/v1"}}
models:
  workhorse:
    memory_gb: 20
    placements:
      - host: studio
        backend: llama_swap
        model_id: workhorse
        model_file: /models/w.gguf
routing:
  tiers: {{normal: [workhorse]}}
  policy:
{policy_yaml}
"#
        );
        Site::from_value("cluster.yaml", serde_yaml_ng::from_str(&yaml).unwrap()).unwrap()
    }

    // Issue #143: context / max_parallel / slots must be positive integers
    // wherever they can be declared (backend, model, placement). Build a valid
    // base site, mutate one knob, and assert the validator rejects it.
    const ISSUE_143_BASE: &str = r#"
version: 2
hosts:
  studio:
    os: macos
    memory_gb: 64
    backend:
      llama_swap: {gateway_url: "http://127.0.0.1:8080/v1"}
models:
  workhorse:
    memory_gb: 20
    placements:
      - host: studio
        backend: llama_swap
        model_id: workhorse
        model_file: /models/w.gguf
routing:
  tiers: {normal: [workhorse]}
"#;

    fn site_with_knob(set: impl FnOnce(&mut Value)) -> Vec<String> {
        let mut raw = serde_yaml_ng::from_str(ISSUE_143_BASE).unwrap();
        set(&mut raw);
        let site = Site::from_value("cluster.yaml", raw).unwrap();
        validate_site(&site)
    }

    #[test]
    fn validate_rejects_non_positive_context() {
        // Positive context is accepted.
        assert!(site_with_knob(|v| {
            v["models"]["workhorse"]["placements"][0]["context"] = Value::from(4096);
        })
        .is_empty());
        // Zero and negative values are rejected at placement and model level.
        let errors = site_with_knob(|v| {
            v["models"]["workhorse"]["placements"][0]["context"] = Value::from(0);
        });
        assert!(
            errors
                .iter()
                .any(|e| e == "models.workhorse.placements[0].context: must be > 0"),
            "{errors:?}"
        );
        let errors = site_with_knob(|v| {
            v["models"]["workhorse"]["context"] = Value::from(-4);
        });
        assert!(
            errors
                .iter()
                .any(|e| e == "models.workhorse.context: must be > 0"),
            "{errors:?}"
        );
        // Non-integer values are rejected too.
        let errors = site_with_knob(|v| {
            v["models"]["workhorse"]["placements"][0]["context"] = Value::from("wide");
        });
        assert!(
            errors.iter().any(
                |e| e == "models.workhorse.placements[0].context: must be an integer > 0"
            ),
            "{errors:?}"
        );
    }

    #[test]
    fn validate_rejects_non_positive_max_parallel() {
        assert!(site_with_knob(|v| {
            v["models"]["workhorse"]["placements"][0]["max_parallel"] = Value::from(4);
        })
        .is_empty());
        let errors = site_with_knob(|v| {
            v["models"]["workhorse"]["placements"][0]["max_parallel"] = Value::from(0);
        });
        assert!(
            errors.iter().any(
                |e| e == "models.workhorse.placements[0].max_parallel: must be > 0"
            ),
            "{errors:?}"
        );
        let errors = site_with_knob(|v| {
            v["models"]["workhorse"]["max_parallel"] = Value::from(0);
        });
        assert!(
            errors
                .iter()
                .any(|e| e == "models.workhorse.max_parallel: must be > 0"),
            "{errors:?}"
        );
        let errors = site_with_knob(|v| {
            v["hosts"]["studio"]["backend"]["llama_swap"]["max_parallel"] = Value::from(-1);
        });
        assert!(
            errors.iter().any(|e| e
                == "hosts.studio.backend.llama_swap.max_parallel: must be > 0"),
            "{errors:?}"
        );
    }

    #[test]
    fn validate_rejects_non_positive_slots() {
        assert!(site_with_knob(|v| {
            v["models"]["workhorse"]["placements"][0]["slots"] = Value::from(2);
        })
        .is_empty());
        let errors = site_with_knob(|v| {
            v["models"]["workhorse"]["placements"][0]["slots"] = Value::from(0);
        });
        assert!(
            errors
                .iter()
                .any(|e| e == "models.workhorse.placements[0].slots: must be > 0"),
            "{errors:?}"
        );
        let errors = site_with_knob(|v| {
            v["hosts"]["studio"]["backend"]["llama_swap"]["slots"] = Value::from(-2);
        });
        assert!(
            errors
                .iter()
                .any(|e| e == "hosts.studio.backend.llama_swap.slots: must be > 0"),
            "{errors:?}"
        );
    }

    // Issue #24: warm-standby policy accepts a list of models, a
    // `{models: [...]}` object, and a `{model: minutes}` object.
    #[test]
    fn warm_standby_policy_forms_validate() {
        for policy in [
            "    warm_standby: [workhorse]",
            "    warm_standby:\n      models: [workhorse]\n      budget_gb: 100",
            "    warm_standby:\n      workhorse: 30",
            "    standby:\n      workhorse: 30",
            "    standby: [workhorse]",
        ] {
            let errors = validate_site(&site_with_policy(policy));
            assert!(
                errors.is_empty(),
                "policy form {policy:?} must validate, got {errors:?}"
            );
        }
    }

    // Issue #24: warm-standby minutes must be a finite number > 0 and the key
    // must name a declared model; list entries keep the unknown-model check.
    #[test]
    fn warm_standby_policy_rejects_bad_models_and_minutes() {
        let errors = validate_site(&site_with_policy("    warm_standby:\n      ghost: 30"));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("routing.policy.warm_standby.ghost")),
            "{errors:?}"
        );
        let errors = validate_site(&site_with_policy("    standby:\n      workhorse: 0"));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("routing.policy.standby.workhorse")),
            "{errors:?}"
        );
        let errors = validate_site(&site_with_policy("    warm_standby: [ghost]"));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("routing.policy.warm_standby[0]")),
            "{errors:?}"
        );
    }
}
