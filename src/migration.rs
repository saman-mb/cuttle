use crate::cluster_edit::{remove_model_from_value, update_yaml};
use anyhow::{anyhow, Result};
use serde_yaml_ng::Value;
use std::path::Path;
/// Upgrade an existing mixed cluster under the normal lock and backup policy.
pub fn migrate_local(path: &Path) -> Result<()> {
    update_yaml(path, "migrate local placements", migrate_local_value)
}

pub fn migrate_local_value(raw: &mut Value) -> Result<()> {
    if let Some(g) = raw.get_mut("gateway").and_then(Value::as_mapping_mut) {
        g.remove("cloud_budget");
        g.remove("local_only");
    }
    let models = raw
        .get("models")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("missing models"))?;
    let removed: Vec<_> = models
        .iter()
        .filter(|(_, v)| v["cloud"] == true || v.get("cloud_params").is_some())
        .filter_map(|(k, _)| k.as_str().map(str::to_owned))
        .collect();
    let mut candidates: Vec<_> = models
        .iter()
        .filter(|(_, v)| {
            v["placements"].as_sequence().is_some_and(|a| !a.is_empty()) && v["embedding"] != true
        })
        .map(|(k, v)| (k.clone(), v["memory_gb"].as_f64().unwrap_or_default()))
        .collect();
    candidates.retain(|(k, _)| !removed.iter().any(|name| k.as_str() == Some(name.as_str())));
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
    if !removed.is_empty() && candidates.is_empty() {
        return Err(anyhow!(
            "No local inference model. Run cuttle setup with a local engine and model."
        ));
    }
    let tiers: Vec<_> = raw["routing"]["tiers"]
        .as_mapping()
        .into_iter()
        .flat_map(|m| m.keys().cloned())
        .collect();
    for name in &removed {
        remove_model_from_value(raw, name)?;
    }
    for model in raw["models"].as_mapping_mut().unwrap().values_mut() {
        if let Some(map) = model.as_mapping_mut() {
            map.remove("cloud");
        }
    }
    for section in ["decisioning", "classifier"] {
        if raw[section]["base_url"]
            .as_str()
            .is_some_and(|url| !crate::render::host_is_local(url))
            || removed.iter().any(|n| raw[section]["model"] == n.as_str())
        {
            raw.as_mapping_mut()
                .ok_or_else(|| anyhow!("missing cluster mapping"))?
                .remove(section);
        }
    }
    if !raw["routing"].is_mapping() {
        return Err(anyhow!("missing routing mapping"));
    }
    let routing = &mut raw["routing"];
    if !removed.is_empty() {
        for tier in tiers {
            if routing["tiers"].get(&tier).is_none() {
                let idx = if tier == "trivial" {
                    candidates.len() - 1
                } else {
                    0
                };
                routing["tiers"][tier] = Value::Sequence(vec![candidates[idx].0.clone()]);
            }
        }
        if removed
            .iter()
            .any(|n| routing["policy"]["overflow"] == n.as_str())
        {
            routing["policy"]["overflow"] = candidates[0].0.clone();
        }
    }
    for key in ["warm_standby", "standby"] {
        if let Some(standby) = routing.get_mut("policy").and_then(|v| v.get_mut(key)) {
            if let Some(map) = standby.as_mapping_mut() {
                for n in &removed {
                    map.remove(n.as_str());
                }
            }
            let list = if standby.is_sequence() {
                Some(standby)
            } else {
                standby.get_mut("models")
            };
            if let Some(xs) = list.and_then(Value::as_sequence_mut) {
                xs.retain(|v| !removed.iter().any(|n| v.as_str() == Some(n.as_str())));
            }
        }
    }
    let prune = |v: &mut Value| {
        if let Some(xs) = v.as_sequence_mut() {
            xs.retain(|x| !removed.iter().any(|n| x.as_str() == Some(n.as_str())));
            if xs.is_empty() && !removed.is_empty() {
                xs.push(candidates[0].0.clone());
            }
        }
    };
    if let Some(pools) = routing.get_mut("pools").and_then(Value::as_mapping_mut) {
        for p in pools.values_mut() {
            if let Some(map) = p.as_mapping_mut() {
                map.remove("local_only");
            }
            if let Some(xs) = p.get_mut("models") {
                prune(xs);
            }
        }
    }
    if let Some(modes) = routing.get_mut("modes").and_then(Value::as_mapping_mut) {
        for p in modes.values_mut() {
            for role in ["fast", "routine", "deep"] {
                if let Some(xs) = p.get_mut(role) {
                    prune(xs);
                }
            }
            if let Some(hosts) = p.get_mut("hosts").and_then(Value::as_mapping_mut) {
                for name in &removed {
                    hosts.remove(name.as_str());
                }
            }
        }
    }
    Ok(())
}
