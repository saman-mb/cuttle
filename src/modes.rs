use crate::schema::load_and_validate;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::path::Path;

pub fn worker_pool(mode: &str, tier: &str) -> &'static str {
    match (mode, tier) {
        (_, "trivial") => "local-fast",
        ("speed", "normal") => "local-coder",
        _ => "local-review",
    }
}

pub fn compile(raw: &Value, cfg: &mut Value) -> Result<()> {
    let routing = &raw["routing"];
    if routing["active_mode"].is_null() {
        return Ok(());
    }
    let mode = routing["active_mode"]
        .as_str()
        .context("mode must be a string")?;
    ensure!(
        matches!(mode, "speed" | "intelligence"),
        "unknown active mode"
    );
    let profile = &routing["modes"][mode];
    ensure!(
        profile.is_null() || profile.is_object(),
        "invalid mode profile"
    );
    let fast = mode == "speed";
    let limits = &profile["limits"];
    ensure!(
        limits.is_null() || limits.is_object(),
        "expected host limits"
    );
    let placements = cfg["placements"]
        .as_array_mut()
        .context("missing placements")?;
    for (host, n) in limits.as_object().into_iter().flatten() {
        let limit = n
            .as_u64()
            .filter(|n| *n > 0)
            .context("invalid concurrency")?;
        ensure!(
            placements.iter().any(|p| p["host"] == *host),
            "unknown host {host}"
        );
        for p in placements.iter_mut().filter(|p| p["host"] == *host) {
            p["max_parallel"] = json!(p["max_parallel"].as_u64().unwrap_or(1).min(limit));
        }
    }
    let hosts = &profile["hosts"];
    ensure!(
        hosts.is_null() || hosts.is_object(),
        "expected model to host lists"
    );
    for (name, ids) in hosts.as_object().into_iter().flatten() {
        let ids = ids
            .as_array()
            .filter(|xs| !xs.is_empty())
            .context("empty host list")?;
        for host in ids {
            ensure!(
                host.is_string()
                    && placements
                        .iter()
                        .any(|p| p["model"] == *name && p["host"] == *host),
                "missing placement {name} on {host}"
            );
        }
    }
    for p in placements.iter_mut() {
        if p["exclusive_group"].is_null() {
            p["exclusive_group"] = json!("mode-engine");
        }
    }
    ensure!(
        profile["thinking"].is_null() || profile["thinking"].is_object(),
        "invalid thinking budgets"
    );
    let mut all = Vec::new();
    for (role, pool, budget) in [
        ("routine", "local-coder", if fast { 512 } else { 2048 }),
        ("fast", "local-fast", if fast { 0 } else { 512 }),
        ("deep", "local-review", if fast { 2048 } else { 8192 }),
    ] {
        let mut names = profile[role].clone();
        if names.is_null() {
            names = cfg["pools"][pool]["models"].clone();
        }
        if names.is_null() {
            names = cfg["pools"]["local-coder"]["models"].clone();
        }
        let ids = names
            .as_array()
            .filter(|a| !a.is_empty())
            .context("need nonempty local pool")?;
        for id in ids {
            ensure!(
                id.is_string()
                    && cfg["placements"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|p| p["model"] == *id)
                    && !cfg["cloud_models"]
                        .as_array()
                        .is_some_and(|a| a.contains(id)),
                "missing local placement for {id}"
            );
            if !all.contains(id) {
                all.push(id.clone());
            }
        }
        ensure!(
            profile["thinking"][role].is_null() || profile["thinking"][role].is_u64(),
            "invalid {role} thinking budget"
        );
        let b = profile["thinking"][role].as_u64().unwrap_or(budget);
        let effort = match b {
            0 => "none",
            1..=512 => "low",
            513..=2048 => "medium",
            _ => "high",
        };
        cfg["pools"][pool] =
            json!({"models":names,"thinking_budget":b,"reasoning_effort":effort,"local_only":true});
    }
    cfg["pools"]["local-worker"] = json!({"models":all,"local_only":true});
    for pool in ["local-worker", "local-fast", "local-coder", "local-review"] {
        cfg["pools"][pool]["hosts"] = hosts.clone();
    }
    cfg["active_mode"] = json!(mode);
    Ok(())
}
pub fn current(path: &Path) -> Result<String> {
    let site = load_and_validate(path)?;
    Ok(site.raw["routing"]["active_mode"]
        .as_str()
        .unwrap_or("legacy")
        .to_owned())
}
pub async fn switch(path: &Path, mode: &str, dry: bool) -> Result<String> {
    let site = load_and_validate(path)?;
    let mut next = site.clone();
    next.raw["routing"]["active_mode"] = mode.into();
    let errors = crate::schema::validate_site(&next);
    ensure!(errors.is_empty(), "{}", errors.join(", "));
    let cfg = crate::router::routing_config(&next);
    let preview = format!(
        "{mode} workers {} limits {} hosts {}",
        cfg["pools"]["local-worker"]["models"],
        next.raw["routing"]["modes"][mode]["limits"]
            .as_mapping()
            .map_or_else(
                || "inherited".to_owned(),
                |m| serde_json::to_string(m).unwrap_or_default()
            ),
        cfg["pools"]["local-worker"]["hosts"]
    );
    if dry {
        return Ok(preview);
    }
    let port = crate::daemon::cluster_ports(Some(path)).0;
    let url = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(8))
        .build()?;
    let cap = client
        .get(format!("{url}/capacity"))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(
        cap["active_leases"] == 0 && cap["queued_requests"] == 0,
        "busy, retry when requests have drained"
    );
    ensure!(
        cap["active_mode"].is_string(),
        "running router lacks mode support"
    );
    let commit = |from: &crate::schema::Site, to: &crate::schema::Site| {
        crate::cluster_edit::update_yaml(path, "worker mode", |raw| {
            ensure!(*raw == from.raw, "cluster changed, retry");
            *raw = to.raw.clone();
            Ok(())
        })
    };
    commit(&site, &next)?;
    let reload = || async {
        let r = client
            .post(format!("{url}/reload"))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        ensure!(r["ok"] == true, "reload rejected");
        Ok::<_, anyhow::Error>(r)
    };
    if let Err(err) = reload().await.and_then(|r| {
        ensure!(
            r["active_mode"] == mode,
            "running router lacks mode support"
        );
        Ok(())
    }) {
        commit(&next, &site)?;
        reload().await.context("rollback reload failed")?;
        return Err(err);
    }
    Ok(preview)
}

pub async fn bench(
    path: &Path,
    model: Option<String>,
    mode: Option<String>,
    workers: usize,
) -> Result<()> {
    let active = current(path)?;
    if let Some(expected) = mode {
        ensure!(
            expected == active,
            "switch to {expected} before benchmarking"
        )
    }
    let site = load_and_validate(path)?;
    let cfg = crate::router::routing_config(&site);
    let pool = if active == "legacy" {
        "local-coder"
    } else {
        "local-worker"
    };
    ensure!(
        !model
            .as_ref()
            .is_some_and(|m| m.starts_with("pool/") || m == "auto"),
        "use a local model name"
    );
    let name = model.unwrap_or_else(|| format!("pool/{pool}"));
    let port = crate::daemon::cluster_ports(Some(path)).0;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(120))
        .build()?;
    let url = format!("http://127.0.0.1:{port}");
    let capacity = client
        .get(format!("{url}/capacity"))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(capacity["active_leases"] == 0, "busy");
    if active != "legacy" {
        ensure!(
            capacity["active_mode"] == active,
            "router and configured modes differ"
        )
    }
    let slots = if name.starts_with("pool/") {
        capacity["pools"][pool]["hardware_slots"]
            .as_u64()
            .unwrap_or(0)
    } else {
        ensure!(
            !cfg["cloud_models"]
                .as_array()
                .is_some_and(|xs| xs.contains(&json!(name))),
            "local models only"
        );
        cfg["placements"]
            .as_array()
            .context("missing placements")?
            .iter()
            .filter(|p| p["model"] == name)
            .filter_map(|p| p["max_parallel"].as_u64())
            .max()
            .unwrap_or(0)
    };
    let max = workers.min(slots as usize);
    ensure!(max > 0, "no available local capacity");
    let key = crate::schema::resolve_master_key(Some(path))?.key;
    let mut best = 0.;
    let mut batches = Vec::new();
    let mut target = 0;
    for n in (1..=max).filter(|i| *i == 1 || i % 2 == 0 || *i == max) {
        let mut jobs = tokio::task::JoinSet::new();
        let start = std::time::Instant::now();
        for i in 0..n {
            let prompt = format!(
                "Return only a JSON array of 32 consecutive integers starting at {}.",
                i + 17
            );
            let req=client.post(format!("{url}/v1/chat/completions")).bearer_auth(&key).json(&json!({"model":name,"temperature":0,"max_tokens":512,"messages":[{"role":"user","content":prompt}]}));
            jobs.spawn(async move {
                let v = req
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?;
                let content = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
                let text = content.trim();
                let text = text
                    .strip_prefix("```json")
                    .or_else(|| text.strip_prefix("```"))
                    .and_then(|s| s.strip_suffix("```"))
                    .unwrap_or(text)
                    .trim();
                let ok = serde_json::from_str::<Vec<usize>>(text).ok()
                    == Some((i + 17..i + 49).collect());
                Ok::<_, anyhow::Error>((ok, v["usage"]["completion_tokens"].as_u64().unwrap_or(0)))
            });
        }
        let (mut correct, mut tokens) = (0, 0);
        while let Some(job) = jobs.join_next().await {
            let (ok, count) = job??;
            correct += usize::from(ok);
            tokens += count;
        }
        let elapsed = start.elapsed().as_secs_f64();
        let score = correct as f64 / elapsed;
        println!("{n} concurrent: {correct}/{n} correct, {:.1} tokens/s, {:.1} correct/min, {elapsed:.2}s",tokens as f64/elapsed,score*60.);
        batches
            .push(json!({"workers":n,"correct":correct,"seconds":elapsed,"output_tokens":tokens}));
        if correct < n || score <= best * 1.05 {
            break;
        }
        best = score;
        target = n;
    }
    let dir = path
        .parent()
        .context("missing cluster directory")?
        .join("benchmarks");
    std::fs::create_dir_all(&dir)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis();
    let result = json!({"mode":active,"target":name,"suggested_workers":target,"batches":batches,"placements":capacity["pools"][pool]["placements"]});
    std::fs::write(
        dir.join(format!("{stamp}.json")),
        serde_json::to_vec_pretty(&result)?,
    )?;
    ensure!(target > 0, "no successful batch");
    println!("Suggested concurrency for this workload: {target}");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn profiles_are_local_and_bounded() {
        let mut cfg = json!({"pools":{"local-coder":{"models":["a"],"local_only":true},"local-fast":{"models":["b"],"local_only":true},"local-review":{"models":["c"],"local_only":true}},"placements":[{"host":"one","model":"a","max_parallel":4},{"host":"two","model":"b","max_parallel":2},{"host":"one","model":"c","max_parallel":2}]});
        let mut raw =
            json!({"routing":{"active_mode":"speed","modes":{"speed":{"limits":{"one":2}}}}});
        compile(&raw, &mut cfg).unwrap();
        assert_eq!(cfg["placements"][0]["max_parallel"], 2);
        assert_eq!(
            cfg["pools"]["local-worker"]["models"],
            json!(["a", "b", "c"])
        );
        assert_eq!(worker_pool("speed", "normal"), "local-coder");
        assert_eq!(worker_pool("intelligence", "normal"), "local-review");
        raw["routing"]["modes"]["speed"]["fast"] = json!(["absent"]);
        assert!(compile(&raw, &mut cfg).is_err());
    }
    #[test]
    fn existing_config_unchanged() {
        let mut cfg = json!({"pools":{}});
        let orig = cfg.clone();
        compile(&json!({}), &mut cfg).unwrap();
        assert_eq!(orig, cfg);
    }
}
