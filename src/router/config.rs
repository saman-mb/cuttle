use serde_json::{json, Map, Value};
use serde_yaml_ng::Value as YamlValue;

use crate::render::resolve_placement_hosts;
use crate::schema::Site;

pub fn tier_description(tier: &str) -> &'static str {
    match tier {
        "trivial" => {
            "A fast local model answers fully: simple factual questions, status checks, single commands, mechanical follow-ups."
        }
        "normal" => {
            "The default local coding tier handles it: routine code edits, running apps and tests, installs, configuration, standard multi-step tasks, ordinary debugging."
        }
        "heavy" => {
            "A frontier model is needed: architecture and design decisions, strategy, research synthesis, deep cross-file debugging, high-stakes judgment."
        }
        "extreme" => {
            "Only the hardest problems: novel architecture, ambiguous high-stakes judgment, very deep cross-repo debugging, long-horizon planning. Use rarely."
        }
        _ => "Pick the smallest tier that handles this request fully.",
    }
}

fn model_summary(name: &str, model: Option<&serde_yaml_ng::Mapping>) -> String {
    let mut parts = Vec::new();
    if let Some(m) = model {
        if let Some(mem) = m.get(YamlValue::from("memory_gb")) {
            if let Some(f) = mem.as_f64() {
                if (f.fract()).abs() < 1e-9 {
                    parts.push(format!("{} GB", f as i64));
                } else {
                    parts.push(format!("{f} GB"));
                }
            }
        }
    }
    if parts.is_empty() {
        name.to_string()
    } else {
        format!("{name} ({})", parts.join(", "))
    }
}

pub fn autogen_criteria(site: &Site) -> Map<String, Value> {
    let mut criteria = Map::new();
    let Some(tiers) = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("tiers")))
        .and_then(|v| v.as_mapping())
    else {
        return criteria;
    };
    let models = site.models_map();

    for (tk, tv) in tiers {
        let Some(tier) = tk.as_str() else { continue };
        let Some(members) = tv.as_sequence() else {
            continue;
        };
        let names: Vec<&str> = members.iter().filter_map(|v| v.as_str()).collect();
        if names.is_empty() {
            continue;
        }
        let summaries: Vec<String> = names
            .iter()
            .map(|m| {
                let model = models
                    .and_then(|mm| mm.get(YamlValue::from(*m)))
                    .and_then(|v| v.as_mapping());
                model_summary(m, model)
            })
            .collect();
        let fleet = if summaries.len() <= 2 {
            summaries.join(" and ")
        } else {
            let last = summaries.last().unwrap();
            format!("{} and {last}", summaries[..summaries.len() - 1].join(", "))
        };
        let desc = tier_description(tier);
        criteria.insert(
            tier.to_string(),
            Value::String(format!("Tier '{tier}' contains {fleet}. {desc}")),
        );
    }
    criteria
}

fn opt_str(map: Option<&serde_yaml_ng::Mapping>, key: &str) -> String {
    map.and_then(|m| m.get(YamlValue::from(key)))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

pub fn routing_config(site: &Site) -> Value {
    let mut cfg = base_config(site);
    if let Err(e) = apply_profile(site, &mut cfg) {
        cfg["pools"] = json!({});
        cfg["mode_error"] = json!(e.to_string());
    }
    cfg
}

fn apply_profile(site: &Site, cfg: &mut Value) -> anyhow::Result<()> {
    crate::modes::compile(&serde_json::to_value(&site.raw)?, cfg)
}

fn base_config(site: &Site) -> Value {
    let routing = site.routing_map();
    let policy = routing
        .and_then(|r| r.get(YamlValue::from("policy")))
        .and_then(|v| v.as_mapping());
    let tiers_yaml = routing
        .and_then(|r| r.get(YamlValue::from("tiers")))
        .and_then(|v| v.as_mapping());

    let user_criteria = routing
        .and_then(|r| r.get(YamlValue::from("criteria")))
        .and_then(|v| v.as_mapping());
    let criteria: Map<String, Value> = match user_criteria {
        Some(uc) if !uc.is_empty() => uc
            .iter()
            .filter_map(|(k, v)| {
                let ks = k.as_str()?;
                let vs = serde_json::to_value(v).ok()?;
                Some((ks.to_string(), vs))
            })
            .collect(),
        _ => autogen_criteria(site),
    };

    let mut wait_map = Map::new();
    let wait_yaml = policy
        .and_then(|p| p.get(YamlValue::from("wait_ms")))
        .and_then(|v| v.as_mapping());
    let wait_default = wait_yaml
        .and_then(|w| w.get(YamlValue::from("default")))
        .and_then(|v| v.as_i64())
        .unwrap_or(5000);
    wait_map.insert("default".into(), json!(wait_default));
    if let Some(wy) = wait_yaml {
        for (k, v) in wy {
            if let (Some(ks), Some(vi)) = (k.as_str(), v.as_i64()) {
                if ks != "default" {
                    wait_map.insert(ks.to_string(), json!(vi));
                }
            }
        }
    }

    let mut tier_order: Vec<String> = Vec::new();
    let mut tiers_out = Map::new();
    if let Some(ty) = tiers_yaml {
        for (k, v) in ty {
            let Some(tier) = k.as_str() else { continue };
            tier_order.push(tier.to_string());
            let members: Vec<String> = v
                .as_sequence()
                .map(|s| {
                    s.iter()
                        .filter_map(|x| x.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            tiers_out.insert(tier.to_string(), json!(members));
        }
    }

    let mut default_tier = policy
        .and_then(|p| p.get(YamlValue::from("default_tier")))
        .and_then(|v| v.as_str())
        .unwrap_or("normal")
        .to_string();
    if !tier_order.is_empty() && !tier_order.iter().any(|t| t == &default_tier) {
        let idx = (tier_order.len() / 2).min(tier_order.len() - 1);
        default_tier = tier_order[idx].clone();
    }

    let decisioning = site.get("decisioning").and_then(|v| v.as_mapping());
    let legacy = site.get("classifier").and_then(|v| v.as_mapping());

    let decisioning_url = {
        let u = opt_str(decisioning, "base_url");
        if !u.is_empty() {
            u
        } else {
            opt_str(legacy, "base_url")
        }
    };
    let decisioning_model = {
        let m = opt_str(decisioning, "model");
        if !m.is_empty() {
            m
        } else {
            opt_str(legacy, "id")
        }
    };
    let decisioning_api_key = opt_str(decisioning, "api_key");
    let decisioning_api_key_env = opt_str(decisioning, "api_key_env");

    let controller_url = site
        .gateway_map()
        .and_then(|g| g.get(YamlValue::from("controller_url")))
        .and_then(|v| v.as_str())
        .unwrap_or("http://127.0.0.1:8099")
        .to_string();

    let overflow = policy
        .and_then(|p| p.get(YamlValue::from("overflow")))
        .and_then(|v| v.as_str())
        .unwrap_or("last")
        .to_string();
    let hysteresis_confidence = policy
        .and_then(|p| p.get(YamlValue::from("hysteresis_confidence")))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.6);
    let direct_local_proxy = policy
        .and_then(|p| p.get(YamlValue::from("direct_local_proxy")))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let queue_timeout_ms = policy
        .and_then(|p| p.get(YamlValue::from("queue_timeout_ms")))
        .and_then(|v| v.as_u64())
        .unwrap_or(120_000);
    // Issue #126: upstream forward timeouts. `routing.policy.*` in
    // cluster.yaml; omitted keys fall back to RouterConfig defaults.
    // `lease_ttl_ms` is the scheduler safety net for wedged leases; absent
    // means derive it from the request timeout.
    let upstream_request_timeout_ms = policy
        .and_then(|p| p.get(YamlValue::from("upstream_request_timeout_ms")))
        .and_then(|v| v.as_u64())
        .unwrap_or(300_000);
    let upstream_idle_timeout_ms = policy
        .and_then(|p| p.get(YamlValue::from("upstream_idle_timeout_ms")))
        .and_then(|v| v.as_u64())
        .unwrap_or(60_000);
    let lease_ttl_ms = policy
        .and_then(|p| p.get(YamlValue::from("lease_ttl_ms")))
        .and_then(|v| v.as_u64());
    let migration_hysteresis = policy
        .and_then(|p| p.get(YamlValue::from("migration_hysteresis")))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.85);
    let migration_cooldown_s = policy
        .and_then(|p| p.get(YamlValue::from("migration_cooldown_s")))
        .and_then(|v| v.as_u64())
        .unwrap_or(60);
    let migration_horizon_turns = policy
        .and_then(|p| p.get(YamlValue::from("migration_horizon_turns")))
        .and_then(|v| v.as_u64())
        .unwrap_or(5);
    let fail_open = policy
        .and_then(|p| p.get(YamlValue::from("fail_open")))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    // Issue #40 knobs live at `routing.<key>` in cluster.yaml and are read from
    // `routing.<key>` in the router config. Forward them verbatim so a cluster
    // author can tune them; omitted keys fall back to RouterConfig defaults.
    let mut tuning = Map::new();
    for key in ["agentic_floor", "context_floor_tokens", "tier_header"] {
        if let Some(val) = routing
            .and_then(|r| r.get(YamlValue::from(key)))
            .and_then(|v| serde_json::to_value(v).ok())
            .filter(|v| !v.is_null())
        {
            tuning.insert(key.to_string(), val);
        }
    }

    let dec_val = decisioning
        .and_then(|m| serde_json::to_value(m).ok())
        .or_else(|| legacy.and_then(|m| serde_json::to_value(m).ok()))
        .unwrap_or(Value::Null);

    let mut model_nodes = Map::new();
    let mut model_hosts = Map::new();
    let mut contexts = Map::new();
    let mut placements_out: Vec<Value> = Vec::new();
    let mut local_models_in_tiers: Vec<String> = Vec::new();
    if let Some(models) = site.models_map() {
        for (mk, mv) in models {
            let Some(model_name) = mk.as_str() else {
                continue;
            };
            // Same host resolution as render_litellm / render_controller:
            // literal `host:` plus every `select:` match that has the backend.
            // First resolved host is the plain model_nodes entry; the full
            // ordered list drives model@host pins.
            let hosts: Vec<Value> = site
                .placements(model_name)
                .iter()
                .flat_map(|p| {
                    let backend = p
                        .get(YamlValue::from("backend"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    resolve_placement_hosts(site, p, backend)
                })
                .fold(Vec::new(), |mut acc, h| {
                    if !acc.iter().any(|v: &Value| v.as_str() == Some(h.as_str())) {
                        acc.push(Value::String(h));
                    }
                    acc
                });
            let host = hosts
                .first()
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                        "unknown".to_string()
                });
            model_nodes.insert(model_name.to_string(), Value::String(host));
            if !hosts.is_empty() {
                model_hosts.insert(model_name.to_string(), Value::Array(hosts));
            }

            let declared = mv
                .get(YamlValue::from("context"))
                .and_then(|v| v.as_u64());
            let placement_ctx = site
                .placements(model_name)
                .iter()
                .filter_map(|p| p.get(YamlValue::from("context")).and_then(|v| v.as_u64()))
                .max();
            if let Some(ctx) = placement_ctx.or(declared) {
                contexts.insert(model_name.to_string(), json!(ctx));
            }

            {
                let model_mem = mv
                    .get(YamlValue::from("memory_gb"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let model_mp = mv
                    .get(YamlValue::from("max_parallel"))
                    .and_then(|v| v.as_u64());
                let family = match crate::model_families::classify_family(model_name) {
                    crate::model_families::Family::Unknown => model_name
                        .split('-')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase(),
                    f => format!("{f:?}").to_ascii_lowercase(),
                };
                let cap = crate::harness::model_capabilities(site, model_name);
                let cap_ctx = cap.context;
                let model_vision = mv
                    .get(YamlValue::from("vision"))
                    .and_then(|v| v.as_bool())
                    .or(cap.vision)
                    .unwrap_or(true);
                for p in site.placements(model_name) {
                    if p.get(YamlValue::from("manual"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    let backend = p
                        .get(YamlValue::from("backend"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if backend.is_empty() {
                        continue;
                    }
                    let model_id = p
                        .get(YamlValue::from("model_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(model_name);
                    let p_ctx = p
                        .get(YamlValue::from("context"))
                        .and_then(|v| v.as_u64())
                        .or(declared)
                        .or(cap_ctx)
                        .unwrap_or(131_072);
                    let p_mp = p.get(YamlValue::from("max_parallel")).and_then(|v| v.as_u64());
                    let p_vision = p
                        .get(YamlValue::from("vision"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(model_vision);
                    for h in resolve_placement_hosts(site, p, backend) {
                        let backend_map = site
                            .hosts_map()
                            .and_then(|hm| hm.get(YamlValue::from(h.as_str())))
                            .and_then(|hv| hv.get(YamlValue::from("backend")))
                            .and_then(|bm| bm.get(YamlValue::from(backend)));
                        let backend_mp = backend_map
                            .and_then(|b| b.get(YamlValue::from("max_parallel")))
                            .and_then(|v| v.as_u64());
                        let gateway_url = backend_map
                            .and_then(|b| b.get(YamlValue::from("gateway_url")))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim_end_matches('/')
                            .to_string();
                        let api_key = backend_map
                            .and_then(|b| b.get(YamlValue::from("api_key")))
                            .and_then(|v| v.as_str())
                            .unwrap_or("local")
                            .to_string();
                        let exclusive_group = backend_map
                            .and_then(|b| b.get(YamlValue::from("exclusive_group")))
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                        let max_parallel = p_mp.or(model_mp).or(backend_mp).unwrap_or(1).max(1);
                        placements_out.push(json!({
                            "model": model_name,
                            "host": h,
                            "backend": backend,
                            "model_id": model_id,
                            "max_parallel": max_parallel,
                            "context": p_ctx,
                            "memory_gb": model_mem,
                            "family": family,
                            "gateway_url": gateway_url,
                            "control_url": backend_map.and_then(|b| b.get("control_url")).and_then(YamlValue::as_str),
                            "coordinator": crate::model_get::host_is_local_in_site(site, &h),
                            "api_key": api_key,
                            "exclusive_group": exclusive_group,
                            "supports_vision": p_vision,
                        }));
                    }
                }
            }
        }
    }

    for members in tiers_out.values() {
        if let Some(arr) = members.as_array() {
            for m in arr {
                if let Some(name) = m.as_str() {
                    if !local_models_in_tiers.iter().any(|x| x == name)
                    {
                        local_models_in_tiers.push(name.to_string());
                    }
                }
            }
        }
    }

    let mut pools_out = Map::new();
    if let Some(pools_yaml) = routing
        .and_then(|r| r.get(YamlValue::from("pools")))
        .and_then(|v| v.as_mapping())
    {
        for (pk, pv) in pools_yaml {
            let Some(pool_name) = pk.as_str() else { continue };
            let Some(pm) = pv.as_mapping() else { continue };
            let models: Vec<String> = pm
                .get(YamlValue::from("models"))
                .and_then(|v| v.as_sequence())
                .map(|s| {
                    s.iter()
                        .filter_map(|x| x.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let thinking_budget = pm
                .get(YamlValue::from("thinking_budget"))
                .and_then(|v| v.as_u64());
            let reasoning_effort = pm
                .get(YamlValue::from("reasoning_effort"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            if !models.is_empty() {
                let mut pool_obj = json!({"models":models});
                if let Some(tb) = thinking_budget {
                    pool_obj["thinking_budget"] = json!(tb);
                }
                if let Some(re) = reasoning_effort {
                    pool_obj["reasoning_effort"] = json!(re);
                }
                pools_out.insert(pool_name.to_string(), pool_obj);
            }
        }
    }
    let tier_local_members = |tier_name: &str| -> Vec<String> {
        tiers_out
            .get(tier_name)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    if !pools_out.contains_key("local-coder") {
        let mut coder_models = tier_local_members("normal");
        if coder_models.is_empty() {
            coder_models = local_models_in_tiers.clone();
        }
        if !coder_models.is_empty() {
            pools_out.insert(
                "local-coder".to_string(),
                json!({ "models": coder_models }),
            );
        }
    }
    if !pools_out.contains_key("local-fast") {
        let fast_models = tier_local_members("trivial");
        if !fast_models.is_empty() {
            pools_out.insert(
                "local-fast".to_string(),
                json!({ "models": fast_models }),
            );
        }
    }

    json!({
        "tier_order": tier_order,
        "tiers": Value::Object(tiers_out),
        "criteria": Value::Object(criteria),
        "decisioning": dec_val,
        "default_tier": default_tier,
        "overflow": overflow,
        "hysteresis_confidence": hysteresis_confidence,
        "fail_open": fail_open,
        "direct_local_proxy": direct_local_proxy,
        "queue_timeout_ms": queue_timeout_ms,
        // Issue #126: request/idle timeouts and lease TTL safety net.
        "upstream_request_timeout_ms": upstream_request_timeout_ms,
        "upstream_idle_timeout_ms": upstream_idle_timeout_ms,
        "lease_ttl_ms": Value::from(lease_ttl_ms),
        "migration_hysteresis": migration_hysteresis,
        "migration_cooldown_s": migration_cooldown_s,
        "migration_horizon_turns": migration_horizon_turns,
        "wait_ms": Value::Object(wait_map),
        "controller_url": controller_url,
        // Issue #127: master API key gating router endpoints, from
        // `routing.api_key` in cluster.yaml. Empty means no key configured.
        "router_api_key": opt_str(routing, "api_key"),
        "decisioning_url": decisioning_url,
        "decisioning_model": decisioning_model,
        "decision_method": opt_str(decisioning, "method"),
        "decisioning_api_key": decisioning_api_key,
        "decisioning_api_key_env": decisioning_api_key_env,
        "model_nodes": Value::Object(model_nodes),
        "model_hosts": Value::Object(model_hosts),
        "contexts": Value::Object(contexts),
        "placements": Value::Array(placements_out),
        "pools": Value::Object(pools_out),
        "routing": Value::Object(tuning),
    })
}

#[cfg(test)]
mod tests {
    use super::routing_config;
    use crate::render::render_controller;
    use crate::schema::{validate_site, Site};

    // Issue #66: `routing.policy.preflight` had no consumer — preflight is
    // controlled by the wait_ms budget (0 skips) and the controller's
    // /ensure call. Clusters that still carry the key must validate cleanly
    // (ignored, not rejected) and the rendered configs must not carry it.
    fn site_with_dead_preflight_key() -> Site {
        let yaml = r#"
name: test-cluster
models:
  m1:
    memory_gb: 8
routing:
  tiers:
    trivial: [m1]
  policy:
    preflight:
      trivial: ensure
      heavy: skip
    wait_ms:
      default: 1500
      trivial: 2500
"#;
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
        Site::from_value("test-cluster.yaml", raw).unwrap()
    }

    #[test]
    fn routing_api_key_is_forwarded_as_router_api_key() {
        // Issue #127: `routing.api_key` in cluster.yaml becomes
        // `router_api_key` in the router config; omitted means empty.
        let yaml = r#"
name: test-cluster
models:
  m1:
    memory_gb: 8
routing:
  api_key: sk-router-1
  tiers:
    trivial: [m1]
"#;
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
        let site = Site::from_value("test-cluster.yaml", raw).unwrap();
        let errs = validate_site(&site);
        assert!(
            !errs.iter().any(|e| e.contains("api_key")),
            "routing.api_key must not produce schema errors: {errs:?}"
        );
        let cfg = routing_config(&site);
        assert_eq!(cfg["router_api_key"], serde_json::json!("sk-router-1"));

        let yaml = yaml.replace("  api_key: sk-router-1\n", "");
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(&yaml).unwrap();
        let site = Site::from_value("test-cluster.yaml", raw).unwrap();
        let cfg = routing_config(&site);
        assert_eq!(cfg["router_api_key"], serde_json::json!(""));
    }

    #[test]
    fn upstream_timeout_policy_keys_reach_router_config() {
        // Issue #126: `routing.policy` carries the new timeout knobs; absent
        // keys fall back to the documented defaults and lease_ttl_ms stays
        // null so the scheduler derives it.
        let yaml = r#"
name: test-cluster
models:
  m1:
    memory_gb: 8
routing:
  tiers:
    trivial: [m1]
  policy:
    upstream_request_timeout_ms: 45000
    upstream_idle_timeout_ms: 5000
    lease_ttl_ms: 90000
"#;
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
        let site = Site::from_value("test-cluster.yaml", raw).unwrap();
        let cfg = routing_config(&site);
        assert_eq!(
            cfg["upstream_request_timeout_ms"],
            serde_json::json!(45000)
        );
        assert_eq!(cfg["upstream_idle_timeout_ms"], serde_json::json!(5000));
        assert_eq!(cfg["lease_ttl_ms"], serde_json::json!(90000));

        let yaml = yaml
            .replace("    upstream_request_timeout_ms: 45000\n", "")
            .replace("    upstream_idle_timeout_ms: 5000\n", "")
            .replace("    lease_ttl_ms: 90000\n", "");
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(&yaml).unwrap();
        let site = Site::from_value("test-cluster.yaml", raw).unwrap();
        let cfg = routing_config(&site);
        assert_eq!(
            cfg["upstream_request_timeout_ms"],
            serde_json::json!(300000)
        );
        assert_eq!(cfg["upstream_idle_timeout_ms"], serde_json::json!(60000));
        assert!(cfg["lease_ttl_ms"].is_null());
    }

    #[test]
    fn dead_preflight_policy_key_is_ignored_not_rejected() {
        let site = site_with_dead_preflight_key();
        let errs = validate_site(&site);
        assert!(
            !errs.iter().any(|e| e.contains("preflight")),
            "preflight key must not produce schema errors: {errs:?}"
        );
    }

    #[test]
    fn rendered_configs_carry_no_preflight_key_but_keep_wait_ms() {
        let site = site_with_dead_preflight_key();

        let router_cfg = routing_config(&site);
        assert!(router_cfg.get("preflight").is_none());
        assert_eq!(router_cfg["wait_ms"]["default"], serde_json::json!(1500));
        assert_eq!(router_cfg["wait_ms"]["trivial"], serde_json::json!(2500));

        let ctl = render_controller(&site).unwrap();
        assert!(ctl.get("preflight").is_none());
        assert_eq!(ctl["wait_ms"]["default"], serde_json::json!(1500));
        assert_eq!(ctl["wait_ms"]["trivial"], serde_json::json!(2500));
    }
}
