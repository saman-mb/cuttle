use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value as JsonValue};
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::nodes::match_hosts;
use crate::schema::Site;

fn yaml_to_json(v: &YamlValue) -> JsonValue {
    serde_json::to_value(v).unwrap_or(JsonValue::Null)
}

fn opt_yaml_str(map: &serde_yaml_ng::Mapping, key: &str) -> Option<String> {
    map.get(YamlValue::from(key))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

fn opt_yaml_bool(map: &serde_yaml_ng::Mapping, key: &str) -> bool {
    map.get(YamlValue::from(key))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Resolve a placement to concrete host names. Literal `host:` is one entry;
/// `select:` expands to every matching host that exposes the named backend
/// (declaration / map order). Empty when nothing matches — callers must not
/// invent a host.
pub fn resolve_placement_hosts(
    site: &Site,
    placement: &serde_yaml_ng::Mapping,
    backend: &str,
) -> Vec<String> {
    if let Some(h) = opt_yaml_str(placement, "host") {
        return vec![h];
    }
    if let Some(select) = placement
        .get(YamlValue::from("select"))
        .and_then(|v| v.as_mapping())
    {
        return match_hosts(site, select)
            .into_iter()
            .filter(|h| site.host_backend(h, backend).is_some())
            .collect();
    }
    Vec::new()
}

fn model_mapping<'a>(site: &'a Site, name: &str) -> Option<&'a serde_yaml_ng::Mapping> {
    site.models_map()?.get(YamlValue::from(name))?.as_mapping()
}

fn f64_field(map: &serde_yaml_ng::Mapping, key: &str) -> Option<f64> {
    map.get(YamlValue::from(key)).and_then(|v| v.as_f64())
}

fn is_cloud_model(site: &Site, name: &str) -> bool {
    model_mapping(site, name)
        .map(|m| opt_yaml_bool(m, "cloud"))
        .unwrap_or(false)
}

/// The effective context window a model was declared with, if any.
fn model_context(site: &Site, name: &str) -> Option<u64> {
    let from_model = model_mapping(site, name)
        .and_then(|m| m.get(YamlValue::from("context")))
        .and_then(|v| v.as_u64());
    site.placements(name)
        .iter()
        .filter_map(|p| p.get(YamlValue::from("context")).and_then(|v| v.as_u64()))
        .max()
        .or(from_model)
}

fn model_hosts(site: &Site, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for placement in site.placements(name) {
        let backend = opt_yaml_str(placement, "backend").unwrap_or_default();
        out.extend(resolve_placement_hosts(site, placement, &backend));
    }
    out.sort();
    out.dedup();
    out
}

fn host_ceiling_gb(site: &Site, host: &str) -> Option<f64> {
    let host_map = site.hosts_map()?.get(YamlValue::from(host))?.as_mapping()?;
    f64_field(host_map, "ceiling_gb").or_else(|| f64_field(host_map, "memory_gb"))
}

/// Hosts where this model alone consumes most of the memory budget. Loading
/// anything else there means evicting it, so such a model is "solo".
fn solo_hosts(site: &Site, name: &str) -> Vec<String> {
    let Some(memory) = model_mapping(site, name).and_then(|m| f64_field(m, "memory_gb")) else {
        return Vec::new();
    };
    model_hosts(site, name)
        .into_iter()
        .filter(|host| host_ceiling_gb(site, host).is_some_and(|ceiling| memory > 0.6 * ceiling))
        .collect()
}

/// A local fallback may share a host with the primary only when the primary is
/// not solo there; otherwise the fallback load would evict the model being served.
fn local_fallback_allowed(site: &Site, local_only: bool, source: &str, target: &str) -> bool {
    if is_cloud_model(site, target) {
        return !local_only;
    }
    let solo = solo_hosts(site, source);
    if solo.is_empty() {
        return true;
    }
    !model_hosts(site, target)
        .iter()
        .any(|host| solo.contains(host))
}

/// A context overflow must never be answered by a model with a smaller window:
/// that is a silent substitution, not a fallback.
fn context_fallback_allowed(site: &Site, local_only: bool, source: &str, target: &str) -> bool {
    if is_cloud_model(site, target) {
        return !local_only;
    }
    match (model_context(site, source), model_context(site, target)) {
        (Some(source_ctx), Some(target_ctx)) => target_ctx >= source_ctx,
        _ => false,
    }
}

fn filter_fallbacks(
    site: &Site,
    map: &serde_yaml_ng::Mapping,
    allowed: impl Fn(&Site, &str, &str) -> bool,
) -> Vec<JsonValue> {
    map.iter()
        .filter_map(|(key, value)| {
            let source = key.as_str()?;
            let targets: Vec<JsonValue> = value
                .as_sequence()
                .map(|seq| {
                    seq.iter()
                        .filter_map(|t| t.as_str())
                        .filter(|target| allowed(site, source, target))
                        .map(|target| JsonValue::String(target.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if targets.is_empty() {
                return None;
            }
            let mut entry = Map::new();
            entry.insert(source.to_string(), JsonValue::Array(targets));
            Some(JsonValue::Object(entry))
        })
        .collect()
}

/// The fallback chains a site renders for `litellm_settings.fallbacks`.
///
/// Hand-written `routing.fallbacks` in cluster.yaml goes stale when tiers
/// change (#70), so a site that declares it gets tier-covered sources replaced
/// by chains derived from the live `routing.tiers`: each tier member falls
/// back to the rest of its tier in tier order — the same chain
/// `cuttle route --json` reports for that tier. Hand-written entries survive
/// only for sources no tier covers. Sites declaring no hand-written
/// fallbacks render no chains.
struct LitellmFallbackPlan {
    /// Render order: derived chains (tier order, then member order), then
    /// retained hand-written entries.
    chains: Vec<(String, Vec<String>)>,
    /// Sources whose chain came from tier derivation, for the provenance
    /// comment. Membership only — order lives in `chains`.
    derived: HashSet<String>,
}

fn litellm_fallback_plan(site: &Site) -> LitellmFallbackPlan {
    let mut plan = LitellmFallbackPlan {
        chains: Vec::new(),
        derived: HashSet::new(),
    };
    // The derivation replaces a declared hand-written map; without one there is
    // nothing to replace and today's output stands.
    let Some(handwritten) = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("fallbacks")))
        .and_then(|v| v.as_mapping())
        .filter(|m| !m.is_empty())
    else {
        return plan;
    };
    let local_only = gateway_local_only(site);

    // A model in several tiers keeps its primary tier: smallest position index
    // (e.g. first in `normal` beats overflow in `trivial`), breaking ties in
    // favor of the later/higher tier.
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(tiers) = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("tiers")))
        .and_then(|v| v.as_mapping())
    {
        let tier_lists: Vec<Vec<&str>> = tiers
            .values()
            .map(|members| {
                members
                    .as_sequence()
                    .map(|s| s.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default()
            })
            .collect();

        let mut primary_tier: std::collections::HashMap<&str, (usize, usize)> =
            std::collections::HashMap::new();
        for (tier_idx, names) in tier_lists.iter().enumerate() {
            for (pos, &source) in names.iter().enumerate() {
                primary_tier
                    .entry(source)
                    .and_modify(|best| {
                        if pos < best.0 || (pos == best.0 && tier_idx > best.1) {
                            *best = (pos, tier_idx);
                        }
                    })
                    .or_insert((pos, tier_idx));
            }
        }

        for (tier_idx, names) in tier_lists.iter().enumerate() {
            for (index, &source) in names.iter().enumerate() {
                if primary_tier.get(source).map(|&(_, t)| t) != Some(tier_idx) {
                    continue;
                }
                if !seen.insert(source.to_string()) {
                    continue;
                }
                // The router never picks a cloud member under local_only
                // (finish_route filters it), so litellm never serves it and a
                // chain from it would be dead config.
                if local_only && is_cloud_model(site, source) {
                    continue;
                }
                let source_is_cloud = is_cloud_model(site, source);
                let targets: Vec<String> = names
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != index)
                    .map(|(_, t)| (*t).to_string())
                    .filter(|t| {
                        local_fallback_allowed(site, local_only, source, t)
                            && (source_is_cloud || !is_cloud_model(site, t))
                    })
                    .collect();
                if !targets.is_empty() {
                    plan.derived.insert(source.to_string());
                    plan.chains.push((source.to_string(), targets));
                }
            }
        }
    }

    // Hand-written entries only for sources the tiers do not cover; a
    // tier-covered source keeps its derived chain even when that chain is
    // empty, so a stale hand-written target cannot slip back in.
    for (key, value) in handwritten {
        let Some(source) = key.as_str() else { continue };
        if seen.contains(source) {
            continue;
        }
        let targets: Vec<String> = value
            .as_sequence()
            .map(|s| {
                s.iter()
                    .filter_map(|v| v.as_str())
                    .filter(|t| local_fallback_allowed(site, local_only, source, t))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !targets.is_empty() {
            plan.chains.push((source.to_string(), targets));
        }
    }
    plan
}

/// Comment lines naming what the rendered `litellm_settings.fallbacks` came
/// from (#70). `render_all` prepends them to litellm.yaml so the file itself
/// says its chains are derived from the live tiers, not copied from the
/// hand-written map.
pub fn litellm_fallbacks_provenance(site: &Site) -> Option<String> {
    let plan = litellm_fallback_plan(site);
    if plan.chains.is_empty() {
        return None;
    }
    let mut text = String::from(
        "# litellm_settings.fallbacks is derived from routing.tiers (#70): each\n\
         # tier member falls back to the rest of its tier in tier order — the chain\n\
         # `cuttle route --json` reports. Hand-written routing.fallbacks entries are\n\
         # kept only for models no tier covers:\n",
    );
    for (source, targets) in &plan.chains {
        let origin = if plan.derived.contains(source) {
            "derived"
        } else {
            "kept"
        };
        text.push_str(&format!("#   {origin}: {source} -> [{}]\n", targets.join(", ")));
    }
    Some(text)
}

fn placement_deployment(
    site: &Site,
    name: &str,
    deployment_name: &str,
    model: &serde_yaml_ng::Mapping,
    placement: &serde_yaml_ng::Mapping,
    host: &str,
) -> Result<JsonValue> {
    let backend_name = opt_yaml_str(placement, "backend")
        .ok_or_else(|| anyhow!("placement for {name} missing backend"))?;
    let backend = site
        .host_backend(host, &backend_name)
        .ok_or_else(|| anyhow!("unknown host/backend {host}/{backend_name}"))?;

    let mut info = Map::new();
    info.insert(
        "id".into(),
        JsonValue::String(format!("{name}-{host}-{backend_name}")),
    );
    if opt_yaml_bool(model, "embedding") {
        info.insert("mode".into(), JsonValue::String("embedding".into()));
    }
    if opt_yaml_bool(model, "vision") {
        info.insert("supports_vision".into(), JsonValue::Bool(true));
    }
    if let Some(context) = placement
        .get(YamlValue::from("context"))
        .and_then(|v| v.as_u64())
        .or_else(|| model.get(YamlValue::from("context")).and_then(|v| v.as_u64()))
    {
        info.insert("context_window".into(), json!(context));
    }

    let model_id = opt_yaml_str(placement, "model_id").unwrap_or_else(|| name.to_string());
    let gateway_url = opt_yaml_str(backend, "gateway_url")
        .ok_or_else(|| anyhow!("backend {host}/{backend_name} missing gateway_url"))?;
    let api_key = opt_yaml_str(backend, "api_key").unwrap_or_else(|| "local".to_string());
    let max_parallel = backend
        .get(YamlValue::from("max_parallel"))
        .and_then(|v| v.as_i64())
        .unwrap_or(1);

    Ok(json!({
        "model_name": deployment_name,
        "litellm_params": {
            "model": format!("openai/{model_id}"),
            "api_base": gateway_url,
            "api_key": api_key,
            "max_parallel_requests": max_parallel,
        },
        "model_info": JsonValue::Object(info),
    }))
}


/// True when a host is on this machine or the tailnet — the only places
/// local-only mode allows traffic to reach.
pub fn host_is_local(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if matches!(
        host,
        "127.0.0.1" | "localhost" | "::1" | "0.0.0.0" | "host.docker.internal"
    ) {
        return true;
    }
    // Private address space is this cluster's own machines: RFC1918 LANs,
    // the Tailscale CGNAT range 100.64.0.0/10, and docker's host alias.
    let octets: Vec<u16> = host
        .split('.')
        .filter_map(|o| o.parse::<u16>().ok())
        .collect();
    if octets.len() == 4 {
        let [a, b, _, _] = [octets[0], octets[1], octets[2], octets[3]];
        if a == 10 {
            return true;
        }
        if a == 172 && (16..=31).contains(&b) {
            return true;
        }
        if a == 192 && b == 168 {
            return true;
        }
        if a == 100 && (64..=127).contains(&b) {
            return true;
        }
    }
    false
}

/// Are telemetry callbacks allowed under local-only mode? litellm's langfuse
/// callback defaults to the public cloud when LANGFUSE_HOST is unset, so an
/// unset or off-box host means the callbacks must be stripped.
pub fn callbacks_allowed_with_host(langfuse_host: Option<&str>) -> bool {
    match langfuse_host {
        Some(host) => host_is_local(host),
        None => false,
    }
}

pub fn gateway_local_only(site: &Site) -> bool {
    site.gateway_map()
        .and_then(|g| g.get(YamlValue::from("local_only")))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn langfuse_host(site: &Site) -> Option<String> {
    if let Ok(host) = std::env::var("LANGFUSE_HOST") {
        return Some(host);
    }
    // The daemon loads the cluster directory's .env; render should agree.
    let env_path = site
        .path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".env");
    let text = fs::read_to_string(env_path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("LANGFUSE_HOST=") {
            return Some(value.trim().trim_matches('"').trim_matches('\'').to_string());
        }
    }
    None
}

pub fn render_litellm(site: &Site) -> Result<JsonValue> {
    let mut model_list = Vec::new();
    let mut deployment_aliases: Vec<(String, String)> = Vec::new();
    if let Some(models) = site.models_map() {
        for (k, v) in models {
            let Some(name) = k.as_str() else { continue };
            let Some(model) = v.as_mapping() else { continue };
            if opt_yaml_bool(model, "cloud") {
                if gateway_local_only(site) {
                    // Local-only mode: the cloud deployment must not exist at
                    // all, so no request path can reach it.
                    continue;
                }
                let cp = model
                    .get(YamlValue::from("cloud_params"))
                    .and_then(|c| c.as_mapping())
                    .ok_or_else(|| anyhow!("cloud model {name} missing cloud_params"))?;
                let cp_model = opt_yaml_str(cp, "model").unwrap_or_default();
                let api_base = opt_yaml_str(cp, "api_base").unwrap_or_default();
                let api_key_env =
                    opt_yaml_str(cp, "api_key_env").unwrap_or_else(|| "API_KEY".to_string());

                let mut params = Map::new();
                params.insert("model".into(), JsonValue::String(format!("openai/{cp_model}")));
                params.insert("api_base".into(), JsonValue::String(api_base));
                params.insert(
                    "api_key".into(),
                    JsonValue::String(format!("os.environ/{api_key_env}")),
                );
                if let Some(eh) = cp.get(YamlValue::from("extra_headers")) {
                    let j = yaml_to_json(eh);
                    if !j.is_null() {
                        params.insert("extra_headers".into(), j);
                    }
                }
                model_list.push(json!({
                    "model_name": name,
                    "litellm_params": JsonValue::Object(params),
                    "model_info": {"id": format!("{name}-cloud")},
                }));
                continue;
            }
            let mut deployments: Vec<(&serde_yaml_ng::Mapping, String)> = Vec::new();
            for placement in site.placements(name) {
                let backend_name = opt_yaml_str(placement, "backend").unwrap_or_default();
                for host in resolve_placement_hosts(site, placement, &backend_name) {
                    deployments.push((placement, host));
                }
            }
            for (index, (placement, host)) in deployments.iter().enumerate() {
                // The first host is the default deployment (plain model name).
                // Every other host gets an alias so the router can pin a
                // request to the host the memory guard actually approved —
                // litellm's least-busy would otherwise pick either one.
                let deployment_name = if index == 0 {
                    name.to_string()
                } else {
                    let alias = format!("{name}@{host}");
                    deployment_aliases.push((name.to_string(), alias.clone()));
                    alias
                };
                model_list.push(placement_deployment(
                    site,
                    name,
                    &deployment_name,
                    model,
                    placement,
                    host,
                )?);
            }
        }
    }

    let gateway = site.gateway_map();
    let router_settings = gateway
        .and_then(|g| g.get(YamlValue::from("router_settings")))
        .map(yaml_to_json)
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| {
            // Observability blind spot (#39): a request that dies in the
            // router before forwarding (guard refusal, cloud block, gateway
            // down) never reaches litellm, so no rendered config here can
            // make it appear in Langfuse. Making it visible requires a
            // pre-forward logging hook in the router itself
            // (src/router/server.rs) — not expressible in this output.
            json!({
                "routing_strategy": "least-busy",
                // A cold model load takes minutes; retrying it doubles the
                // memory pressure and turns one swap into a storm. Fallbacks
                // are explicit (and filtered); the router owns retry policy.
                "num_retries": 0,
                "allowed_fails": 2,
                "cooldown_time": 30,
                "timeout": 600,
            })
        });

    let mut litellm_settings = gateway
        .and_then(|g| g.get(YamlValue::from("litellm_settings")))
        .map(yaml_to_json)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    litellm_settings
        .entry("drop_params")
        .or_insert(JsonValue::Bool(true));

    if gateway_local_only(site)
        && !callbacks_allowed_with_host(langfuse_host(site).as_deref())
    {
        // An unset LANGFUSE_HOST means litellm would default to the public
        // cloud — the opposite of what local-only promises.
        litellm_settings.remove("success_callback");
        litellm_settings.remove("failure_callback");
    } else {
        ensure_langfuse_callbacks(&mut litellm_settings);
    }

    let local_only = gateway_local_only(site);
    // #70: fallbacks come from the live tier chain, not from a possibly stale
    // hand-written routing.fallbacks map (sites without one render none).
    let plan = litellm_fallback_plan(site);
    let mut fallback_list = Vec::new();
    for (source, targets) in &plan.chains {
        let mut entry = Map::new();
        entry.insert(
            source.clone(),
            JsonValue::Array(targets.iter().map(|t| JsonValue::String(t.clone())).collect()),
        );
        fallback_list.push(JsonValue::Object(entry));
    }
    if let Some(routing) = site.routing_map() {
        if let Some(ctx_fb) = routing
            .get(YamlValue::from("context_window_fallbacks"))
            .and_then(|v| v.as_mapping())
        {
            let mut list = filter_fallbacks(site, ctx_fb, |s, src, tgt| {
                context_fallback_allowed(s, local_only, src, tgt)
            });
            for (base_model, alias) in &deployment_aliases {
                let mut targets = vec![JsonValue::String(base_model.clone())];
                if let Some(seq) = ctx_fb
                    .get(YamlValue::from(base_model.as_str()))
                    .and_then(|v| v.as_sequence())
                {
                    for t in seq.iter().filter_map(|v| v.as_str()) {
                        if context_fallback_allowed(site, local_only, base_model, t) {
                            targets.push(JsonValue::String(t.to_string()));
                        }
                    }
                }
                let mut entry = Map::new();
                entry.insert(alias.clone(), JsonValue::Array(targets));
                list.push(JsonValue::Object(entry));
            }
            if !list.is_empty() {
                litellm_settings.insert("context_window_fallbacks".into(), JsonValue::Array(list));
            }
        }
    }
    for (base_model, alias) in &deployment_aliases {
        // A pinned deployment falls back to the plain name first (the other
        // host), then walks the same chain the base model derives.
        let mut targets = vec![JsonValue::String(base_model.clone())];
        if let Some((_, chain)) = plan.chains.iter().find(|(s, _)| s == base_model) {
            targets.extend(chain.iter().map(|t| JsonValue::String(t.clone())));
        }
        let mut entry = Map::new();
        entry.insert(alias.clone(), JsonValue::Array(targets));
        fallback_list.push(JsonValue::Object(entry));
    }
    if !fallback_list.is_empty() {
        litellm_settings.insert("fallbacks".into(), JsonValue::Array(fallback_list));
    }

    Ok(json!({
        "model_list": model_list,
        "router_settings": router_settings,
        "litellm_settings": JsonValue::Object(litellm_settings),
    }))
}

fn callback_mentions_langfuse(v: &JsonValue) -> bool {
    match v {
        JsonValue::Array(items) => items.iter().any(|i| i.as_str() == Some("langfuse")),
        JsonValue::String(s) => s.split(',').any(|c| c.trim() == "langfuse"),
        _ => false,
    }
}

/// litellm only records a failed call when failure_callback is registered:
/// a site declaring just `success_callback: [langfuse]` renders 500s (engine
/// down, connection refused) with zero Langfuse ERROR observations (#39).
/// When the site uses langfuse callbacks and the local-only strip gate has
/// not fired, both success_callback and failure_callback must name langfuse.
/// Sites that never opted into langfuse callbacks are left untouched.
fn ensure_langfuse_callbacks(litellm_settings: &mut Map<String, JsonValue>) {
    if !["success_callback", "failure_callback"]
        .iter()
        .any(|k| litellm_settings.get(*k).is_some_and(callback_mentions_langfuse))
    {
        return;
    }
    for key in ["success_callback", "failure_callback"] {
        match litellm_settings.get(key) {
            None => {
                litellm_settings.insert(key.to_string(), json!(["langfuse"]));
            }
            Some(JsonValue::Array(items)) if !items.iter().any(|i| i.as_str() == Some("langfuse")) => {
                let mut items = items.clone();
                items.push(json!("langfuse"));
                litellm_settings.insert(key.to_string(), JsonValue::Array(items));
            }
            Some(JsonValue::String(s)) if !s.split(',').any(|c| c.trim() == "langfuse") => {
                litellm_settings.insert(key.to_string(), json!(format!("{s},langfuse")));
            }
            _ => {}
        }
    }
}

fn yaml_scalar_to_flag_str(v: &YamlValue) -> Option<String> {
    match v {
        YamlValue::String(s) => Some(s.clone()),
        YamlValue::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Issue #35: MTP speculative decoding is opt-in by presence — when the
/// placement's model_file has a sibling `mtp-*.gguf` (same dir, or the
/// unsloth `MTP/` subdir), the repo ships an MTP head and llama-server takes
/// it via `--model-draft`. The match is a case-insensitive base-name prefix:
/// `mtp-<stem>` where either the stem or the model's base name (extension
/// stripped) is a prefix of the other, so a sharded base model still finds
/// the unsharded head. Unreadable dirs and no match render nothing (the cmd
/// stays byte-identical to a site without MTP heads).
fn mtp_draft_sibling(model_file: &str) -> Option<String> {
    let path = Path::new(model_file);
    let dir = path.parent()?;
    let model_stem = path.file_stem()?.to_string_lossy().to_lowercase();

    let mut best: Option<(usize, String)> = None;
    for candidate_dir in [dir.to_path_buf(), dir.join("MTP")] {
        let Ok(entries) = fs::read_dir(candidate_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let Some(rest) = name.strip_prefix("mtp-") else {
                continue;
            };
            let Some(stem) = rest.strip_suffix(".gguf") else {
                continue;
            };
            let matched = model_stem.starts_with(stem) || stem.starts_with(&model_stem);
            if !matched {
                continue;
            }
            let path = entry.path().to_string_lossy().into_owned();
            // Longest base-name match wins; ties go to the first name seen
            // so the render is deterministic.
            if best.as_ref().is_none_or(|(best_len, _)| stem.len() > *best_len) {
                best = Some((stem.len(), path));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn cmd_for_placement(
    backend: &serde_yaml_ng::Mapping,
    placement: &serde_yaml_ng::Mapping,
) -> Result<String> {
    let launcher = opt_yaml_str(backend, "launcher")
        .ok_or_else(|| anyhow!("backend needs a launcher to render llama-swap"))?;
    let model_file = opt_yaml_str(placement, "model_file")
        .ok_or_else(|| anyhow!("llama_swap placement missing model_file"))?;
    let mut parts = vec![launcher, "-m".to_string(), model_file.clone()];
    if let Some(ctx) = placement.get(YamlValue::from("context")) {
        if let Some(s) = yaml_scalar_to_flag_str(ctx) {
            parts.push("-c".to_string());
            parts.push(s);
        }
    }
    if let Some(flags) = placement
        .get(YamlValue::from("flags"))
        .and_then(|v| v.as_mapping())
    {
        for (k, v) in flags {
            let Some(key) = k.as_str() else { continue };
            let flag = if key.starts_with('-') {
                key.to_string()
            } else {
                format!("--{key}")
            };
            if v.as_bool() == Some(true) {
                parts.push(flag);
            } else if v.as_bool() != Some(false) && !v.is_null() {
                if let Some(s) = yaml_scalar_to_flag_str(v) {
                    parts.push(flag);
                    parts.push(s);
                }
            }
        }
    }
    // Issue #35: an explicit model-draft/md flag above is the user's call and
    // wins; detection only fills in when they declared nothing.
    let explicit_draft = placement
        .get(YamlValue::from("flags"))
        .and_then(|v| v.as_mapping())
        .is_some_and(|m| {
            m.keys().filter_map(|k| k.as_str()).any(|k| {
                matches!(k.to_lowercase().trim_start_matches('-'), "model-draft" | "md")
            })
        });
    if !explicit_draft {
        if let Some(draft) = mtp_draft_sibling(&model_file) {
            parts.push("--model-draft".to_string());
            parts.push(draft);
        }
    }
    Ok(parts.join(" "))
}

pub fn render_llama_swap(site: &Site, host: &str) -> Result<Option<JsonValue>> {
    let Some(backend) = site.host_backend(host, "llama_swap") else {
        return Ok(None);
    };

    let mut models = Map::new();
    let mut model_order = Vec::new();
    let mut embeds = Vec::new();
    let mut embed_set = HashSet::new();

    if let Some(site_models) = site.models_map() {
        for (k, v) in site_models {
            let Some(name) = k.as_str() else { continue };
            let Some(model) = v.as_mapping() else { continue };
            if opt_yaml_bool(model, "cloud") {
                continue;
            }
            for placement in site.placements(name) {
                if opt_yaml_str(placement, "backend").as_deref() != Some("llama_swap") {
                    continue;
                }
                let hosts = resolve_placement_hosts(site, placement, "llama_swap");
                if !hosts.iter().any(|h| h == host) {
                    continue;
                }
                let key = opt_yaml_str(placement, "model_id").unwrap_or_else(|| name.to_string());
                let cmd = cmd_for_placement(backend, placement)?;
                let model_file = opt_yaml_str(placement, "model_file").unwrap_or_default();
                let quoted_file = serde_json::to_string(&model_file)?;
                let stop = format!("pkill -f {quoted_file}");
                model_order.push(key.clone());
                models.insert(key.clone(), json!({ "cmd": cmd, "cmdStop": stop }));
                if opt_yaml_bool(model, "embedding") {
                    embed_set.insert(key.clone());
                    embeds.push(key);
                }
            }
        }
    }

    let timeout = backend
        .get(YamlValue::from("health_check_timeout"))
        .and_then(|v| v.as_i64())
        .unwrap_or(900);

    let groups = if !embeds.is_empty() {
        let chat_members: Vec<String> = model_order
            .into_iter()
            .filter(|m| !embed_set.contains(m))
            .collect();
        json!({
            "chat": {
                "swap": true,
                "exclusive": true,
                "members": chat_members,
            },
            "embeddings": {
                "swap": false,
                "exclusive": false,
                "persistent": true,
                "members": embeds,
            }
        })
    } else {
        json!({
            "chat": {
                "swap": true,
                "exclusive": true,
                "members": model_order,
            }
        })
    };

    Ok(Some(json!({
        "healthCheckTimeout": timeout,
        "logLevel": "info",
        "models": JsonValue::Object(models),
        "groups": groups,
    })))
}

pub fn render_controller(site: &Site) -> Result<JsonValue> {
    let policy = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("policy")))
        .and_then(|v| v.as_mapping());

    let mut models = Map::new();
    if let Some(site_models) = site.models_map() {
        for (k, v) in site_models {
            let Some(name) = k.as_str() else { continue };
            let Some(model) = v.as_mapping() else { continue };
            let mem = model
                .get(YamlValue::from("memory_gb"))
                .map(yaml_to_json)
                .unwrap_or(JsonValue::Null);
            if opt_yaml_bool(model, "cloud") {
                models.insert(
                    name.to_string(),
                    json!({
                        "memory_gb": mem,
                        "cloud": true,
                        "placements": [],
                    }),
                );
                continue;
            }
            let mut placements = Vec::new();
            for p in site.placements(name) {
                let backend_name = opt_yaml_str(p, "backend").unwrap_or_default();
                for host in resolve_placement_hosts(site, p, &backend_name) {
                    let Some(backend) = site.host_backend(&host, &backend_name) else {
                        continue;
                    };
                    let gateway_url = opt_yaml_str(backend, "gateway_url").unwrap_or_default();
                    let control_url = opt_yaml_str(backend, "control_url")
                        .unwrap_or_else(|| gateway_url.clone());
                    let model_id =
                        opt_yaml_str(p, "model_id").unwrap_or_else(|| name.to_string());
                    let manual = opt_yaml_bool(backend, "manual");
                    let mut rendered = Map::new();
                    rendered.insert("host".into(), JsonValue::String(host));
                    rendered.insert("backend".into(), JsonValue::String(backend_name.clone()));
                    rendered.insert("model_id".into(), JsonValue::String(model_id));
                    rendered.insert("control_url".into(), JsonValue::String(control_url));
                    rendered.insert("gateway_url".into(), JsonValue::String(gateway_url));
                    rendered.insert("manual".into(), JsonValue::Bool(manual));
                    // Declared windows / concurrency must reach the ensure path
                    // (oMLX set_context, load-aware max_parallel scoring).
                    // Placement overrides the model; max_parallel then falls
                    // back to the host backend. Omit either field when unset.
                    if let Some(context) = p
                        .get(YamlValue::from("context"))
                        .and_then(|v| v.as_u64())
                        .or_else(|| {
                            model
                                .get(YamlValue::from("context"))
                                .and_then(|v| v.as_u64())
                        })
                    {
                        rendered.insert("context".into(), json!(context));
                    }
                    if let Some(max_parallel) = p
                        .get(YamlValue::from("max_parallel"))
                        .and_then(|v| v.as_u64())
                        .or_else(|| {
                            model
                                .get(YamlValue::from("max_parallel"))
                                .and_then(|v| v.as_u64())
                        })
                        .or_else(|| {
                            backend
                                .get(YamlValue::from("max_parallel"))
                                .and_then(|v| v.as_u64())
                        })
                    {
                        rendered.insert("max_parallel".into(), json!(max_parallel));
                    }
                    if let Some(thinking_budget) = p
                        .get(YamlValue::from("thinking_budget"))
                        .and_then(|v| v.as_u64())
                        .or_else(|| {
                            model
                                .get(YamlValue::from("thinking_budget"))
                                .and_then(|v| v.as_u64())
                        })
                    {
                        rendered.insert("thinking_budget".into(), json!(thinking_budget));
                    }
                    if opt_yaml_str(backend, "kind").as_deref() == Some("supervised") {
                        rendered.insert("kind".into(), JsonValue::String("supervised".into()));
                        rendered.insert(
                            "command".into(),
                            JsonValue::String(opt_yaml_str(backend, "command").unwrap_or_default()),
                        );
                        let port = backend
                            .get(YamlValue::from("port"))
                            .map(yaml_to_json)
                            .unwrap_or(JsonValue::Null);
                        rendered.insert("port".into(), port);
                        rendered.insert(
                            "readiness_path".into(),
                            JsonValue::String(
                                opt_yaml_str(backend, "readiness_path")
                                    .unwrap_or_else(|| "/v1/models".into()),
                            ),
                        );
                    }
                    placements.push(JsonValue::Object(rendered));
                }
            }
            models.insert(
                name.to_string(),
                json!({
                    "memory_gb": mem,
                    "placements": placements,
                }),
            );
        }
    }

    let idle_minutes = policy
        .and_then(|p| p.get(YamlValue::from("idle_minutes")))
        .and_then(|v| v.as_f64())
        .unwrap_or(15.0);
    let headroom_gb = policy
        .and_then(|p| p.get(YamlValue::from("headroom_gb")))
        .and_then(|v| v.as_f64())
        .unwrap_or(8.0);
    let max_host_memory_pct = policy
        .and_then(|p| p.get(YamlValue::from("max_host_memory_pct")))
        .and_then(|v| v.as_f64())
        .map(|v| if v <= 1.0 { v * 100.0 } else { v })
        .unwrap_or(85.0)
        .clamp(50.0, 98.0);
    let sweep_seconds = policy
        .and_then(|p| p.get(YamlValue::from("sweep_seconds")))
        .and_then(|v| v.as_f64())
        .unwrap_or(60.0);
    // Issue #24: warm-standby policy — forwarded verbatim (list, `{models: [...]}`
    // or `{model: minutes}`); the controller's ControllerConfig normalizes it.
    let warm_standby = ["warm_standby", "standby"]
        .iter()
        .filter_map(|k| policy.and_then(|p| p.get(YamlValue::from(*k))))
        .next()
        .map(yaml_to_json)
        .filter(|v| !v.is_null());
    // Issue #66: `routing.policy.preflight` is deliberately not read — preflight
    // behaviour is controlled by the wait_ms budget (0 skips) and the
    // controller's /ensure call. Existing cluster.yaml files that still carry
    // the key are ignored, not rejected.
    let wait_ms = policy
        .and_then(|p| p.get(YamlValue::from("wait_ms")))
        .map(yaml_to_json)
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| json!({}));
    let tiers = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("tiers")))
        .map(yaml_to_json)
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| json!({}));

    let mut hosts_out = Map::new();
    if let Some(site_hosts) = site.hosts_map() {
        for (hk, hv) in site_hosts {
            let Some(hname) = hk.as_str() else { continue };
            let Some(hmap) = hv.as_mapping() else { continue };
            let mut hobj = Map::new();
            if let Some(os) = opt_yaml_str(hmap, "os") {
                hobj.insert("os".into(), json!(os));
            }
            if let Some(chip) = opt_yaml_str(hmap, "chip") {
                hobj.insert("chip".into(), json!(chip));
            }
            if let Some(gpu) = opt_yaml_str(hmap, "gpu") {
                hobj.insert("gpu".into(), json!(gpu));
            }
            if let Some(mem) = hmap.get(YamlValue::from("memory_gb")).map(yaml_to_json) {
                hobj.insert("memory_gb".into(), mem);
            }
            if let Some(ceil) = hmap.get(YamlValue::from("ceiling_gb")).map(yaml_to_json) {
                hobj.insert("ceiling_gb".into(), ceil);
            }
            let mut is_local = false;
            let mut address: Option<String> = None;
            let mut host_backends = Map::new();
            if let Some(bmap) = hmap
                .get(YamlValue::from("backend"))
                .and_then(|v| v.as_mapping())
            {
                for (bk, bv) in bmap {
                    let Some(bm) = bv.as_mapping() else { continue };
                    let gateway_url = opt_yaml_str(bm, "gateway_url");
                    let control_url = opt_yaml_str(bm, "control_url")
                        .or_else(|| gateway_url.clone());
                    if let Some(bname) = bk.as_str() {
                        let mut bobj = Map::new();
                        if let Some(gw) = &gateway_url {
                            bobj.insert("gateway_url".into(), json!(gw));
                        }
                        if let Some(ctrl) = &control_url {
                            bobj.insert("control_url".into(), json!(ctrl));
                        }
                        if opt_yaml_bool(bm, "manual") {
                            bobj.insert("manual".into(), json!(true));
                        }
                        if let Some(kind) = opt_yaml_str(bm, "kind") {
                            bobj.insert("kind".into(), json!(kind));
                        }
                        host_backends.insert(bname.to_string(), JsonValue::Object(bobj));
                    }
                    if let Some(u) = control_url {
                        if let Some(host_part) = extract_url_host(&u) {
                            if matches!(host_part.as_str(), "127.0.0.1" | "localhost" | "::1" | "0.0.0.0") {
                                is_local = true;
                            } else if address.is_none() {
                                address = Some(host_part);
                            }
                        }
                    }
                }
            }
            if let Some(agent_url) = opt_yaml_str(hmap, "agent_url") {
                hobj.insert("agent_url".into(), json!(agent_url));
                if address.is_none() {
                    if let Some(host_part) = extract_url_host(&agent_url) {
                        if matches!(host_part.as_str(), "127.0.0.1" | "localhost" | "::1" | "0.0.0.0") {
                            is_local = true;
                        } else {
                            address = Some(host_part);
                        }
                    }
                }
            }
            if !host_backends.is_empty() {
                hobj.insert("backends".into(), JsonValue::Object(host_backends));
            }
            hobj.insert("is_local".into(), json!(is_local));
            if let Some(addr) = address {
                hobj.insert("address".into(), json!(addr));
            }
            hosts_out.insert(hname.to_string(), JsonValue::Object(hobj));
        }
    }

    let cluster_name = site
        .raw
        .get("name")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let mut out = Map::new();
    if let Some(cname) = cluster_name {
        out.insert("cluster_name".into(), json!(cname));
    }
    out.insert("idle_minutes".into(), json!(idle_minutes));
    out.insert("headroom_gb".into(), json!(headroom_gb));
    out.insert("max_host_memory_pct".into(), json!(max_host_memory_pct));
    out.insert("sweep_seconds".into(), json!(sweep_seconds));
    if let Some(ws) = warm_standby {
        out.insert("warm_standby".into(), ws);
    }
    out.insert("wait_ms".into(), wait_ms);
    out.insert("tiers".into(), tiers);
    out.insert("hosts".into(), JsonValue::Object(hosts_out));
    out.insert("models".into(), JsonValue::Object(models));
    Ok(JsonValue::Object(out))
}

fn extract_url_host(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))
        .unwrap_or(url.trim());
    let authority = rest.split('/').next()?;
    let host = if authority.starts_with('[') {
        authority.strip_prefix('[')?.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty()).then(|| host.to_string())
}

/// The context window a model declares, if any. Harnesses are told this so
/// they refuse long prompts locally instead of shipping them to a model that
/// will reject them.
fn declared_context(site: &Site, name: &str) -> Option<u64> {
    let from_model = model_mapping(site, name)
        .and_then(|m| m.get(YamlValue::from("context")))
        .and_then(|v| v.as_u64());
    site.placements(name)
        .iter()
        .filter_map(|p| p.get(YamlValue::from("context")).and_then(|v| v.as_u64()))
        .max()
        .or(from_model)
}

pub fn render_opencode(site: &Site) -> JsonValue {
    let gateway = site.gateway_map();
    let key = gateway
        .and_then(|g| opt_yaml_str(g, "master_key"))
        .unwrap_or_else(|| "sk-local-gateway".to_string());
    let port = gateway
        .and_then(|g| g.get(YamlValue::from("port")))
        .and_then(|v| v.as_i64())
        .unwrap_or(4000);

    let mut models = Map::new();
    if let Some(site_models) = site.models_map() {
        for (k, _) in site_models {
            let Some(name) = k.as_str() else { continue };
            let context = declared_context(site, name).unwrap_or(1_048_576);
            models.insert(
                name.to_string(),
                json!({
                    "name": name,
                    "reasoning": true,
                    "attachment": true,
                    "tool_call": true,
                    "temperature": true,
                    "limit": {"context": context, "output": 32768},
                    "cost": {"input": 0, "output": 0},
                }),
            );
        }
    }
    // `auto` can land on any model, so advertise the widest declared window
    // rather than a fixed guess: the router still picks what fits.
    let widest = models
        .values()
        .filter_map(|m| m["limit"]["context"].as_u64())
        .max()
        .unwrap_or(1_048_576);
    models.insert(
        "auto".to_string(),
        json!({
            "name": "auto",
            "reasoning": true,
            "attachment": true,
            "tool_call": true,
            "temperature": true,
            "limit": {"context": widest, "output": 32768},
            "cost": {"input": 0, "output": 0},
        }),
    );

    let rcfg = crate::router::routing_config(site);
    if let Some(pools) = rcfg.get("pools").and_then(|v| v.as_object()) {
        let mut names: Vec<&String> = pools.keys().collect();
        names.sort();
        for pool_name in names {
            let members = pools[pool_name]
                .get("models")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let min_cw = members
                .iter()
                .filter_map(|m| m.as_str())
                .filter_map(|m| declared_context(site, m))
                .min()
                .unwrap_or(131_072);
            let pool_id = format!("pool/{pool_name}");
            models.insert(
                pool_id.clone(),
                json!({
                    "name": pool_id,
                    "reasoning": true,
                    "attachment": true,
                    "tool_call": true,
                    "temperature": true,
                    "limit": {"context": min_cw, "output": 32768},
                    "cost": {"input": 0, "output": 0},
                }),
            );
        }
    }

    json!({
        "provider": {
            "litellm": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "LiteLLM Gateway",
                "options": {
                    "baseURL": format!("http://127.0.0.1:{port}/v1"),
                    "apiKey": key,
                },
                "models": JsonValue::Object(models),
            }
        }
    })
}

pub fn render_pi(site: &Site) -> JsonValue {
    let gateway = site.gateway_map();
    let key = gateway
        .and_then(|g| opt_yaml_str(g, "master_key"))
        .unwrap_or_else(|| "sk-local-gateway".to_string());

    let mut models = Vec::new();
    if let Some(site_models) = site.models_map() {
        for (k, _) in site_models {
            let Some(name) = k.as_str() else { continue };
            let context = declared_context(site, name).unwrap_or(1_048_576);
            models.push(json!({
                "id": name,
                "name": name,
                "contextWindow": context,
                "maxTokens": 32768,
                "input": ["text", "image"],
                "reasoning": true,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            }));
        }
    }

    let rcfg = crate::router::routing_config(site);
    if let Some(pools) = rcfg.get("pools").and_then(|v| v.as_object()) {
        let mut names: Vec<&String> = pools.keys().collect();
        names.sort();
        for pool_name in names {
            let members = pools[pool_name]
                .get("models")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let min_cw = members
                .iter()
                .filter_map(|m| m.as_str())
                .filter_map(|m| declared_context(site, m))
                .min()
                .unwrap_or(131_072);
            let tb = pools[pool_name].get("thinking_budget").and_then(|v| v.as_u64());
            let re = pools[pool_name].get("reasoning_effort").and_then(|v| v.as_str());
            let reasoning = !(tb == Some(0) || re == Some("none"));
            let pool_id = format!("pool/{pool_name}");
            models.push(json!({
                "id": pool_id,
                "name": pool_id,
                "contextWindow": min_cw,
                "maxTokens": 32768,
                "input": ["text", "image"],
                "reasoning": reasoning,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            }));
        }
    }

    json!({
        "providers": {
            "gateway": {
                "name": "Local Gateway (LiteLLM)",
                "baseUrl": "http://localhost:4000/v1",
                "api": "openai-completions",
                "apiKey": key,
                "authHeader": true,
                "models": models,
            }
        }
    })
}

/// #34 decision preamble for llama-swap.<host>.yaml: the live config is owned
/// by llm-host (config.sh + scripts/gen-swap-config.sh + systemd), so the
/// rendered file must say it is advisory and never applied over the live one.
pub const LLAMA_SWAP_ADVISORY: &str = "\
# ADVISORY ONLY — the live llama-swap config is owned by llm-host
# (config.sh + scripts/gen-swap-config.sh + systemd). Never apply this
# file over it. See GitHub issue #34.
";

pub fn render_all(site: &Site, outdir: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
    let out = outdir.as_ref();
    fs::create_dir_all(out)?;
    let mut written = Vec::new();

    let write_json = |name: &str, val: &JsonValue, written: &mut Vec<PathBuf>| -> Result<()> {
        let path = out.join(name);
        let mut text = serde_json::to_string_pretty(val)?;
        text.push('\n');
        fs::write(&path, text)?;
        written.push(path);
        Ok(())
    };

    let litellm = render_litellm(site)?;
    let mut litellm_text = serde_yaml_ng::to_string(&litellm)?;
    // #70: the rendered file must say its fallbacks came from the live tiers.
    if let Some(comment) = litellm_fallbacks_provenance(site) {
        litellm_text = format!("{comment}{litellm_text}");
    }
    let litellm_path = out.join("litellm.yaml");
    fs::write(&litellm_path, litellm_text)?;
    written.push(litellm_path);
    if let Some(hosts) = site.hosts_map() {
        for (h_key, _) in hosts {
            if let Some(host) = h_key.as_str() {
                if let Some(doc) = render_llama_swap(site, host)? {
                    // #34: llm-host owns the live llama-swap config; the
                    // rendered file is advisory only, never applied over it.
                    let path = out.join(format!("llama-swap.{host}.yaml"));
                    let text = format!(
                        "{LLAMA_SWAP_ADVISORY}{}",
                        serde_yaml_ng::to_string(&doc)?
                    );
                    fs::write(&path, text)?;
                    written.push(path);
                }
            }
        }
    }
    write_json("controller.json", &render_controller(site)?, &mut written)?;
    write_json("harness-opencode.json", &render_opencode(site), &mut written)?;
    write_json("harness-pi.json", &render_pi(site), &mut written)?;

    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn llama_swap_site(model_file: &str, extra_placement_yaml: &str) -> Site {
        let yaml = format!(
            r#"
hosts:
  testhost:
    backend:
      llama_swap:
        launcher: /opt/llama.cpp/llama-server
models:
  qwen:
    placements:
      - host: testhost
        backend: llama_swap
        model_file: {model_file}
{extra}"#,
            model_file = model_file,
            extra = extra_placement_yaml
        );
        let raw: YamlValue = serde_yaml_ng::from_str(&yaml).unwrap();
        Site::from_value("test-cluster.yaml", raw).unwrap()
    }

    fn rendered_cmd(site: &Site) -> String {
        let doc = render_llama_swap(site, "testhost").unwrap().unwrap();
        doc["models"]["qwen"]["cmd"].as_str().unwrap().to_string()
    }

    // Issue #35: a sibling mtp-<model>.gguf means the repo ships an MTP head;
    // the rendered cmd must pass it to llama-server as --model-draft.
    #[test]
    fn sibling_mtp_gguf_renders_model_draft_flag() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("Qwen4-35B-A3B-Q8_0.gguf");
        fs::write(&model, b"x").unwrap();
        let draft = dir.path().join("mtp-Qwen4-35B-A3B-Q8_0.gguf");
        fs::write(&draft, b"x").unwrap();
        let site = llama_swap_site(&model.to_string_lossy(), "");
        let cmd = rendered_cmd(&site);
        assert!(
            cmd.ends_with(&format!(" --model-draft {}", draft.display())),
            "{cmd}"
        );
    }

    // Sharded base model: the MTP head drops the shard suffix, so the match is
    // a case-insensitive base-name prefix, not an exact stem equality.
    #[test]
    fn sharded_model_matches_unsharded_mtp_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf");
        fs::write(&model, b"x").unwrap();
        let draft = dir.path().join("mtp-Qwen4-35B-A3B.gguf");
        fs::write(&draft, b"x").unwrap();
        let site = llama_swap_site(&model.to_string_lossy(), "");
        let cmd = rendered_cmd(&site);
        assert!(
            cmd.ends_with(&format!(" --model-draft {}", draft.display())),
            "{cmd}"
        );
    }

    #[test]
    fn mtp_detection_is_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("q8_0.gguf");
        fs::write(&model, b"x").unwrap();
        let draft = dir.path().join("MTP-Q8_0.GGUF");
        fs::write(&draft, b"x").unwrap();
        let site = llama_swap_site(&model.to_string_lossy(), "");
        let cmd = rendered_cmd(&site);
        assert!(
            cmd.ends_with(&format!(" --model-draft {}", draft.display())),
            "{cmd}"
        );
    }

    // Byte-identical regression guard: no sibling means no draft flag.
    #[test]
    fn no_mtp_sibling_renders_byte_identical_cmd() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("Q8_0.gguf");
        fs::write(&model, b"x").unwrap();
        fs::write(dir.path().join("unrelated.gguf"), b"x").unwrap();
        let site = llama_swap_site(&model.to_string_lossy(), "");
        assert_eq!(
            rendered_cmd(&site),
            format!("/opt/llama.cpp/llama-server -m {}", model.display())
        );
    }

    #[test]
    fn mtp_sibling_for_a_different_model_is_not_picked_up() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("Q8_0.gguf");
        fs::write(&model, b"x").unwrap();
        fs::write(dir.path().join("mtp-other-model.gguf"), b"x").unwrap();
        let site = llama_swap_site(&model.to_string_lossy(), "");
        assert_eq!(
            rendered_cmd(&site),
            format!("/opt/llama.cpp/llama-server -m {}", model.display())
        );
    }

    // Unsloth layout: MTP/mtp-<model>.gguf in a sibling MTP/ subdir.
    #[test]
    fn mtp_subdir_sibling_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("Qwen4-35B-A3B-Q8_0.gguf");
        fs::write(&model, b"x").unwrap();
        let mtp_dir = dir.path().join("MTP");
        fs::create_dir(&mtp_dir).unwrap();
        let draft = mtp_dir.join("mtp-Qwen4-35B-A3B-Q8_0.gguf");
        fs::write(&draft, b"x").unwrap();
        let site = llama_swap_site(&model.to_string_lossy(), "");
        let cmd = rendered_cmd(&site);
        assert!(
            cmd.ends_with(&format!(" --model-draft {}", draft.display())),
            "{cmd}"
        );
    }

    // Explicit flags win: opt-in-by-presence never duplicates or overrides a
    // user-declared draft flag.
    #[test]
    fn explicit_model_draft_flag_wins_over_detection() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("Q8_0.gguf");
        fs::write(&model, b"x").unwrap();
        fs::write(dir.path().join("mtp-Q8_0.gguf"), b"x").unwrap();
        let site = llama_swap_site(
            &model.to_string_lossy(),
            "        flags:\n          model-draft: /custom/draft.gguf\n",
        );
        let cmd = rendered_cmd(&site);
        assert!(cmd.contains("--model-draft /custom/draft.gguf"), "{cmd}");
        assert!(!cmd.contains("mtp-Q8_0.gguf"), "{cmd}");
    }
}
