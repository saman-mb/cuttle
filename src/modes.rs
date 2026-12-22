use crate::schema::load_and_validate;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::path::Path;

// Only inspect the requested action. Quoted source data must not set the floor.
pub(crate) fn worker_floor(prompt: &str, tools: bool) -> &'static str {
    let first = prompt.trim_start().lines().next().unwrap_or_default();
    let lower = first.chars().take(240).collect::<String>().to_lowercase();
    let action = lower.trim_start_matches("goal:").trim_start()
        .trim_start_matches("please ").trim_start();
    let verb = action.split_whitespace().next().unwrap_or_default();
    if tools || matches!(verb,
        "add" | "apply" | "build" | "calculate" | "change" | "compute" | "configure"
        | "create" | "debug" | "deploy" | "design" | "diagnose" | "edit" | "execute"
        | "fix" | "implement" | "install" | "investigate" | "modify" | "patch"
        | "refactor" | "remove" | "review" | "run" | "test" | "trace" | "update"
        | "use" | "verify" | "write")
        || (verb == "read" && action.contains("calculate"))
    {
        "normal"
    } else {
        "trivial"
    }
}

pub(crate) fn reviewed_tier(first: &str, review: Option<&str>, floor: &str) -> &'static str {
    ["extreme", "heavy", "normal", "trivial"].into_iter()
        .find(|tier| first == *tier || review == Some(*tier) || floor == *tier)
        .unwrap_or("normal")
}

pub fn worker_pool(mode: &str, tier: &str) -> &'static str {
    match (mode, tier) {
        (_, "trivial") => "local-fast",
        ("speed", "normal") => "local-coder",
        _ => "local-review",
    }
}

/// Resolve the overall objective separately from the worker's own task.
pub fn profile_for_tier(tier: &str) -> &'static str {
    match tier {
        "trivial" | "normal" => "speed",
        _ => "intelligence",
    }
}

pub async fn resolve(path: &Path, context: &str) -> Result<String> {
    let active = current(path)?;
    if active != "auto" {
        return Ok(if active == "legacy" {
            "pool/local-coder"
        } else {
            "pool/local-worker"
        }
        .into());
    }
    ensure!(
        !context.trim().is_empty(),
        "supply the swarm objective with --context"
    );
    let port = crate::daemon::cluster_ports(Some(path)).0;
    let site = load_and_validate(path)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(16))
        .build()?;
    let answer =
        crate::credentials::router(client.post(format!("http://127.0.0.1:{port}/route")), &site)
            .json(&json!({"swarm_context":context}))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
    let mode = answer["worker_mode"]
        .as_str()
        .context("router did not resolve a swarm profile")?;
    ensure!(
        matches!(mode, "speed" | "intelligence"),
        "invalid worker mode"
    );
    Ok(format!("pool/local-worker-{mode}"))
}

pub const SWARM_POOL: &str = "pool/local-worker-swarm";

pub fn worker_pool_id(id: &str) -> bool {
    matches!(
        id,
        "pool/local-worker"
            | "pool/local-worker-speed"
            | "pool/local-worker-intelligence"
            | SWARM_POOL
    )
}

/// Explicit selection never changes the daemon-wide profile or the classifier.
pub fn explicit_worker(path: &Path, name: &str) -> Result<String> {
    let site = load_and_validate(path)?;
    let pool = format!("local-worker-{name}");
    let cfg = crate::router::routing_config(&site);
    ensure!(
        cfg["pools"][&pool].is_object(),
        "profile {name} is not configured for this cluster"
    );
    Ok(format!("pool/{pool}"))
}

pub(crate) async fn capacity_snapshot(site: &crate::schema::Site) -> Result<Value> {
    let port = crate::daemon::cluster_ports(Some(&site.path)).0;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(3))
        .build()?;
    let cap = crate::credentials::router(
        client.get(format!("http://127.0.0.1:{port}/capacity")),
        site,
    )
    .send()
    .await?;
    ensure!(cap.status().is_success(), "router capacity unavailable");
    Ok(cap.json().await?)
}

pub async fn capacity(path: &Path) -> Result<String> {
    let site = load_and_validate(path)?;
    let cap = capacity_snapshot(&site).await?;
    let mut slots = json!({});
    for (name, pool) in cap["pools"].as_object().context("router has no pools")? {
        let id = format!("pool/{name}");
        if worker_pool_id(&id) {
            slots[id] = json!(pool["hardware_slots"].as_u64().unwrap_or(0));
        }
    }
    Ok(slots.to_string())
}

pub fn compile(raw: &Value, cfg: &mut Value) -> Result<()> {
    let swarm = &raw["routing"]["modes"]["swarm"];
    if !swarm.is_null() {
        // Keep this pool separate from the two classifier targets. It goes directly
        // through the local scheduler and needs no additional model per request.
        let profile = swarm.as_object().context("invalid swarm profile")?;
        ensure!(
            profile
                .keys()
                .all(|k| matches!(k.as_str(), "models" | "hosts" | "limits")),
            "swarm accepts models, hosts and limits only"
        );
        let names = swarm["models"]
            .as_array()
            .filter(|v| !v.is_empty())
            .context("swarm requires explicit local models")?;
        let placements = cfg["placements"].as_array().context("missing placements")?;
        for name in names {
            ensure!(
                name.is_string() && placements.iter().any(|p| p["model"] == *name),
                "missing local swarm placement for {name}"
            );
        }
        for key in ["hosts", "limits"] {
            ensure!(
                swarm[key].is_null() || swarm[key].is_object(),
                "invalid swarm {key}"
            );
        }
        let hosts = &swarm["hosts"];
        for (name, ids) in hosts.as_object().into_iter().flatten() {
            ensure!(
                names.iter().any(|v| v == name)
                    && ids.as_array().is_some_and(|list| !list.is_empty()
                        && list.iter().all(|id| id.is_string()
                            && placements
                                .iter()
                                .any(|p| p["model"] == *name && p["host"] == *id))),
                "invalid swarm hosts for {name}"
            );
        }
        for (host, limit) in swarm["limits"].as_object().into_iter().flatten() {
            ensure!(
                limit.as_u64().is_some_and(|n| n > 0)
                    && placements.iter().any(|p| {
                        let model = &p["model"];
                        p["host"] == *host
                            && names.contains(model)
                            && hosts[model.as_str().unwrap_or_default()]
                                .as_array()
                                .is_none_or(|a| a.contains(&p["host"]))
                    }),
                "invalid swarm limit for {host}"
            );
        }
        cfg["pools"]["local-worker-swarm"] = json!({
            "models":names,"hosts":hosts,"limits":swarm["limits"],
            "thinking_budget":0,"reasoning_effort":"none"
        });
    }
    compile_defaults(raw, cfg)
}

fn compile_defaults(raw: &Value, cfg: &mut Value) -> Result<()> {
    let routing = &raw["routing"];
    if routing["active_mode"].is_null() {
        return Ok(());
    }
    let mode = routing["active_mode"]
        .as_str()
        .context("mode must be a string")?;
    if mode == "auto" {
        // Share leases across profiles. The ordinary pool advertises the speed ceiling.
        let mut speed = cfg.clone();
        let mut deep = cfg.clone();
        for (profile, target) in [("speed", &mut speed), ("intelligence", &mut deep)] {
            let mut settings = raw.clone();
            settings["routing"]["active_mode"] = json!(profile);
            compile_defaults(&settings, target)?;
        }
        for (profile, target) in [("speed", speed), ("intelligence", deep)] {
            for role in ["worker", "fast", "coder", "review"] {
                let key = format!("local-{role}");
                let pool = target["pools"][&key].clone();
                if profile == "speed" {
                    cfg["pools"][&key] = pool.clone();
                }
                cfg["pools"][format!("{key}-{profile}")] = pool;
            }
        }
        cfg["active_mode"] = json!("auto");
        return Ok(());
    }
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
        .as_array()
        .context("missing placements")?;
    for (host, n) in limits.as_object().into_iter().flatten() {
        n.as_u64()
            .filter(|n| *n > 0)
            .context("invalid concurrency")?;
        ensure!(
            placements.iter().any(|p| p["host"] == *host),
            "unknown host {host}"
        );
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
                        .any(|p| p["model"] == *id),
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
        cfg["pools"][pool] = json!({"models":names,"thinking_budget":b,"reasoning_effort":effort});
    }
    cfg["pools"]["local-worker"] = json!({"models":all});
    for pool in ["local-worker", "local-fast", "local-coder", "local-review"] {
        cfg["pools"][pool]["hosts"] = hosts.clone();
        cfg["pools"][pool]["limits"] = limits.clone();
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
    let preview = if mode == "auto" {
        format!(
            "auto: speed workers {} · intelligence workers {}",
            cfg["pools"]["local-worker-speed"]["models"],
            cfg["pools"]["local-worker-intelligence"]["models"]
        )
    } else {
        format!(
            "{mode} workers {} limits {} hosts {}",
            cfg["pools"]["local-worker"]["models"],
            next.raw["routing"]["modes"][mode]["limits"]
                .as_mapping()
                .map_or_else(
                    || "inherited".to_owned(),
                    |m| serde_json::to_string(m).unwrap_or_default()
                ),
            cfg["pools"]["local-worker"]["hosts"]
        )
    };
    if dry {
        return Ok(preview);
    }
    activate(path, &site, &next).await?;
    Ok(preview)
}

/// Names are UI labels only. Keep credentials and URLs out of actions and logs.
pub fn engines(
    raw: &serde_yaml_ng::Value,
) -> std::collections::BTreeMap<String, serde_yaml_ng::Value> {
    use serde_yaml_ng::Value as Y;
    let mut names = std::collections::BTreeMap::new();
    if let Some(choices) = raw["decision_engines"].as_mapping() {
        for (label, choice) in choices {
            if let Some(name) = label.as_str() {
                names.insert(name.to_owned(), choice.clone());
            }
        }
    } else if let Some(models) = raw["models"].as_mapping() {
        for (alias, model) in models {
            if model["embedding"] == true {
                continue;
            }
            for p in model["placements"].as_sequence().into_iter().flatten() {
                let (Some(host), Some(backend)) = (p["host"].as_str(), p["backend"].as_str())
                else {
                    continue;
                };
                let endpoint = &raw["hosts"][host]["backend"][backend];
                let Some(url) = p["gateway_url"]
                    .as_str()
                    .or_else(|| endpoint["gateway_url"].as_str())
                else {
                    continue;
                };
                let Some(id) = p["model_id"].as_str().or_else(|| alias.as_str()) else {
                    continue;
                };
                let mut entry = Y::Mapping(Default::default());
                entry["model"] = id.into();
                entry["base_url"] = url.into();
                for key in ["api_key", "api_key_env"] {
                    if p["gateway_url"].is_null() && !endpoint[key].is_null() {
                        entry[key] = endpoint[key].clone();
                    }
                }
                let label = crate::model_get::precision_label(
                    alias.as_str().unwrap_or(id),
                    &[p["quant"].as_str().unwrap_or(""), p["model_file"].as_str().unwrap_or(""), id],
                );
                names.insert(format!("{label} @ {host}/{backend}"), entry);
            }
        }
    }
    let current = &raw["decisioning"];
    if let Some(model) = current["model"]
        .as_str()
        .filter(|_| !names.values().any(|v| v == current))
    {
        let mut name = model.to_owned();
        while names.contains_key(&name) {
            name.push('*');
        }
        names.insert(name, current.clone());
    }
    names
}

pub async fn select_engine(path: &Path, name: &str) -> Result<String> {
    let site = load_and_validate(path)?;
    let choices = engines(&site.raw);
    let choice = choices
        .get(name)
        .context("decision engine no longer available")?;
    ensure!(choice.is_mapping(), "invalid decision engine");
    let mut next = site.clone();
    next.raw["decision_engines"] = serde_yaml_ng::to_value(&choices)?;
    next.raw["decisioning"] = choice.clone();
    let errors = crate::schema::validate_site(&next);
    ensure!(errors.is_empty(), "{}", errors.join(", "));
    activate(path, &site, &next).await?;
    Ok(format!("Decision engine: {name}"))
}

async fn activate(
    path: &Path,
    site: &crate::schema::Site,
    next: &crate::schema::Site,
) -> Result<()> {
    let mode = next.raw["routing"]["active_mode"]
        .as_str()
        .unwrap_or_default();
    let port = crate::daemon::cluster_ports(Some(path)).0;
    let url = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(8))
        .build()?;
    let cap = crate::credentials::router(client.get(format!("{url}/capacity")), site)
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
        crate::cluster_edit::update_yaml(path, "routing settings", |raw| {
            ensure!(*raw == from.raw, "cluster changed, retry");
            *raw = to.raw.clone();
            Ok(())
        })
    };
    commit(site, next)?;
    let reload = || async {
        let r = crate::credentials::router(client.post(format!("{url}/reload")), site)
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
        commit(next, site)?;
        reload().await.context("rollback reload failed")?;
        return Err(err);
    }
    Ok(())
}

/// Issue #130: hard per-batch deadline for the capacity sweep. A wedged
/// generation must not inflate the measured concurrency.
const SWEEP_DEADLINE_SECS: u64 = 300;

/// Synthetic realistic-context prompt: ~10K tokens (≈40KB) of neutral
/// reference text plus a verifiable question. Deterministic and
/// cluster-agnostic on purpose, so the sweep probes realistic sessions
/// instead of toy prompts (issue #130).
fn sweep_prompt(i: usize) -> String {
    let filler = [
        "Release notes summarize the change surface, migration steps and known regressions for this revision.",
        "Configuration reference entries describe each field, its default value and the effect of overriding it.",
        "Runbook sections capture the alert conditions, the first diagnostics and the escalation path for operators.",
        "Design records document the context, the decision and the tradeoffs the team accepted at the time.",
    ];
    let mut prompt = String::with_capacity(48_000);
    for (group, line) in filler.iter().enumerate() {
        for round in 1..=90 {
            prompt.push_str(line);
            prompt.push_str(&format!(" Item {}.{}.", group + 1, round));
            prompt.push('\n');
        }
    }
    prompt.push_str(&format!(
        "\nUsing only the numbering above, answer so responses stay verifiable: return a JSON array of 32 consecutive integers starting at {}.",
        i + 17
    ));
    prompt
}

struct SweepVerdict {
    maximum_tested: usize,
    sustained: usize,
    failed: Vec<usize>,
    complete: bool,
    message: String,
    passed: bool,
}

fn capacity_verdict(probes: &[(usize, bool)], advertised: usize) -> SweepVerdict {
    let maximum_tested = probes.iter().map(|(n, _)| *n).max().unwrap_or(0);
    let sustained = sustainable_concurrency(probes);
    let failed: Vec<_> = probes
        .iter()
        .filter_map(|(n, ok)| (!ok).then_some(*n))
        .collect();
    let complete = (1..=advertised).all(|n| probes.iter().any(|(tested, _)| *tested == n));
    let passed = !probes.is_empty() && failed.is_empty();
    let result = if complete && passed {
        format!("workload holds the advertised {advertised} slots")
    } else if complete && sustained < advertised {
        format!("measured shortfall against {advertised} advertised slots")
    } else if passed {
        format!("sustained at least {sustained} concurrent requests, full capacity unverified")
    } else {
        "inconsistent or incomplete sweep, full capacity unverified".into()
    };
    let message = format!("Maximum tested {maximum_tested}, highest sustained {sustained}, failed levels {failed:?}. {result}");
    SweepVerdict {
        maximum_tested,
        sustained,
        failed,
        complete,
        message,
        passed,
    }
}

/// Issue #130: pure sweep measurement — the largest probed concurrency whose
/// batch fully completed (every request correct inside the deadline).
pub(crate) fn sustainable_concurrency(probes: &[(usize, bool)]) -> usize {
    probes
        .iter()
        .filter(|(_, ok)| *ok)
        .map(|(n, _)| *n)
        .max()
        .unwrap_or(0)
}

pub async fn bench(
    path: &Path,
    model: Option<String>,
    mode: Option<String>,
    workers: usize,
) -> Result<()> {
    let active = current(path)?;
    let manual = mode.as_deref() == Some("swarm");
    if manual {
        explicit_worker(path, "swarm")?;
    } else if let Some(expected) = mode.as_deref() {
        ensure!(expected == active, "activate {expected} before benchmarking");
    }
    let site = load_and_validate(path)?;
    let cfg = crate::router::routing_config(&site);
    let pool = if manual {
        "local-worker-swarm"
    } else if active == "legacy" {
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
    let capacity = crate::credentials::router(client.get(format!("{url}/capacity")), &site)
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
    let mut best = 0.;
    let mut batches = Vec::new();
    let mut target = 0;
    let mut probes = Vec::new();
    for n in 1..=max {
        let start = std::time::Instant::now();
        // Issue #130: realistic ~10K-token session, bounded by a hard deadline
        // so a wedged generation cannot inflate the measurement.
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(SWEEP_DEADLINE_SECS),
            async {
                let mut jobs = tokio::task::JoinSet::new();
                for i in 0..n {
                    let req = crate::credentials::gateway(client.post(format!("{url}/v1/chat/completions")), &site).json(&json!({"model":name,"temperature":0,"max_tokens":512,"messages":[{"role":"user","content":sweep_prompt(i)}]}));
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
                let mut correct = 0;
                let mut tokens = 0;
                while let Some(job) = jobs.join_next().await {
                    let (ok, count) = job??;
                    correct += usize::from(ok);
                    tokens += count;
                }
                Ok::<_, anyhow::Error>((correct, tokens))
            },
        )
        .await;
        let elapsed = start.elapsed().as_secs_f64();
        let (correct, tokens, sustained) = match outcome {
            Ok(Ok((correct, tokens))) => (correct, tokens, correct == n),
            Ok(Err(err)) => {
                eprintln!("{n} concurrent batch failed: {err}");
                (0, 0, false)
            }
            Err(_) => {
                eprintln!("{n} concurrent batch exceeded the {SWEEP_DEADLINE_SECS}s deadline");
                (0, 0, false)
            }
        };
        probes.push((n, sustained));
        let score = correct as f64 / elapsed;
        println!("{n} concurrent: {correct}/{n} correct, {:.1} tokens/s, {:.1} correct/min, {elapsed:.2}s",tokens as f64/elapsed,score*60.);
        batches
            .push(json!({"workers":n,"correct":correct,"seconds":elapsed,"output_tokens":tokens,"sustainable":sustained}));
        // Issue #130: probe the full range — the honest verdict needs every
        // step measured, not just the first regression. Throughput picks the
        // suggested worker count; sustained batches pick the measured limit.
        if sustained && score > best * 1.05 {
            best = score;
            target = n;
        }
    }
    let dir = path
        .parent()
        .context("missing cluster directory")?
        .join("benchmarks");
    std::fs::create_dir_all(&dir)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis();
    let verdict = capacity_verdict(&probes, slots as usize);
    let result = json!({
        "mode": mode.as_deref().unwrap_or(&active), "target": name,
        "suggested_workers": target, "sustainable_concurrency": verdict.sustained,
        "maximum_tested": verdict.maximum_tested, "failed_levels": verdict.failed,
        "full_sweep": verdict.complete, "advertised_slots": slots,
        "batches": batches, "placements": capacity["pools"][pool]["placements"]
    });
    std::fs::write(
        dir.join(format!("{stamp}.json")),
        serde_json::to_vec_pretty(&result)?,
    )?;
    if target > 0 {
        println!("Suggested concurrency for throughput on this workload: {target}");
    }
    ensure!(verdict.passed, "{}", verdict.message);
    println!("{}", verdict.message);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn profiles_are_local_and_bounded() {
        let mut cfg = json!({"pools":{"local-coder":{"models":["a"]},"local-fast":{"models":["b"]},"local-review":{"models":["c"]}},"placements":[{"host":"one","model":"a","max_parallel":4},{"host":"two","model":"b","max_parallel":2},{"host":"one","model":"c","max_parallel":2}]});
        let mut raw =
            json!({"routing":{"active_mode":"speed","modes":{"speed":{"limits":{"one":2}}}}});
        compile(&raw, &mut cfg).unwrap();
        assert_eq!(cfg["placements"][0]["max_parallel"], 4);
        assert_eq!(cfg["pools"]["local-worker"]["limits"]["one"], 2);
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
    fn swarm_profiles_keep_independent_hosts_budgets_and_caps() {
        let raw = json!({"routing":{"active_mode":"auto","modes":{
            "speed":{"limits":{"one":4},"hosts":{"a":["one"]}},
            "intelligence":{"limits":{"one":1},"thinking":{"deep":3000}}
        }}});
        let mut cfg = json!({"pools":{"local-coder":{"models":["a"]}},"placements":[
            {"host":"one","model":"a","max_parallel":6,"context":2048,"model_id":"x","memory_gb":1,"backend":"omlx","family":"a"}]});
        compile(&raw, &mut cfg).unwrap();
        assert_eq!(profile_for_tier("normal"), "speed");
        assert_eq!(profile_for_tier("heavy"), "intelligence");
        assert_eq!(
            cfg["pools"]["local-review-intelligence"]["thinking_budget"],
            3000
        );
        assert_eq!(cfg["pools"]["local-fast-speed"]["thinking_budget"], 0);
        assert_eq!(
            cfg["pools"]["local-worker-speed"]["hosts"]["a"],
            json!(["one"])
        );
        let scheduler = crate::router::ClusterScheduler::from_router_config(&cfg);
        let cap = scheduler.capacity_snapshot(&Default::default());
        for (mode, limit) in [("speed", 4), ("intelligence", 1)] {
            assert_eq!(
                cap["pools"][format!("local-worker-{mode}")]["placements"][0]["max_parallel"],
                limit
            );
        }
        assert_eq!(cfg["placements"][0]["max_parallel"], 6);
    }

    #[test]
    fn engine_choices_keep_native_method_and_existing_configuration() {
        let raw=serde_yaml_ng::from_str("decisioning: {model: original, base_url: 'http://localhost/v1'}\ndecision_engines:\n  fast: {model: small, base_url: 'http://localhost:8001/v1', method: decisions}").unwrap();
        let choices = engines(&raw);
        assert_eq!(choices["fast"]["method"], "decisions");
        assert_eq!(choices["original"], raw["decisioning"]);
    }

    #[test]
    fn existing_config_unchanged() {
        let mut cfg = json!({"pools":{}});
        let orig = cfg.clone();
        compile(&json!({}), &mut cfg).unwrap();
        assert_eq!(orig, cfg);
    }

    // Issue #130: the capacity decision is pure — fake measured/advertised
    // values only. The live sweep stays opt-in behind `cuttle bench` and is
    // never exercised from unit tests.
    #[test]
    fn capacity_verdict_distinguishes_partial_sweeps_and_measured_failures() {
        for (probes, advertised, ok, phrase) in [
            (vec![(1, true), (2, true)], 8, true, "at least 2"),
            (vec![(1, true), (2, false)], 8, false, "failed levels [2]"),
            (vec![(1, true), (2, true)], 2, true, "holds"),
            (vec![(1, true), (2, false)], 2, false, "shortfall"),
            (vec![(1, false), (2, true)], 2, false, "failed levels [1]"),
        ] {
            let verdict = capacity_verdict(&probes, advertised);
            assert_eq!(verdict.passed, ok);
            assert_eq!(verdict.maximum_tested, 2);
            assert!(verdict.message.contains(phrase), "{}", verdict.message);
        }
    }

    #[test]
    fn reliability_manual_pool_is_independent_of_default_limits() {
        for mode in ["auto", "speed", "intelligence"] {
            let raw = json!({"routing":{"active_mode":mode,"modes":{
                "speed":{"limits":{"one":1,"two":1}},
                "intelligence":{"limits":{"one":2}},
                "swarm":{"models":["a"]}
            }}});
            let mut cfg = json!({"pools":{"local-coder":{"models":["a"]}},"placements":[
                {"host":"one","model":"a","max_parallel":4,"context":2048,"model_id":"m","memory_gb":1,"backend":"first","family":"a"},
                {"host":"two","model":"a","max_parallel":4,"context":2048,"model_id":"m","memory_gb":1,"backend":"first","family":"a"}
            ]});
            compile(&raw, &mut cfg).unwrap();
            let sched = crate::router::ClusterScheduler::from_router_config(&cfg);
            let cap = sched.capacity_snapshot(&Default::default());
            assert_eq!(cap["pools"]["local-worker-swarm"]["hardware_slots"], 8);
            assert_eq!(
                cap["pools"]["local-worker"]["hardware_slots"],
                if mode == "intelligence" { 6 } else { 2 }
            );
        }
    }

    #[test]
    fn resident_coordinator_can_run_alongside_workers_without_loading_or_overriding_exclusivity() {
        use crate::router::{scheduler::ScheduleRequest, ClusterScheduler};
        for mode in ["auto", "speed", "intelligence"] {
            for (loaded, group, allowed) in [
                (true, None, true),
                (false, None, false),
                (true, Some("shared"), false),
                (true, Some("mode-engine"), false),
            ] {
                let raw = json!({"routing":{"active_mode":mode,"modes":{
                    "swarm":{"models":["small"],"limits":{"node":2}}
                }}});
                let placement = |id: &str| json!({"model":id,"model_id":id,"host":"node",
                    "backend":"engine","family":"unit","max_parallel":2,"context":4096,
                    "memory_gb":1,"exclusive_group":group});
                let mut cfg = json!({"pools":{"local-coder":{"models":["large"]}},
                    "placements":[placement("small"),placement("large")]});
                compile(&raw, &mut cfg).unwrap();
                let sched = std::sync::Arc::new(ClusterScheduler::from_router_config(&cfg));
                sched.update_cluster_state(&json!({"backends":{"node/engine":{
                    "host":"node","backend":"engine","models":[{"id":"small"},{"id":"large","loaded":loaded}]
                }}}));
                let acquire = |req| sched.acquire_lease(&req, &Default::default(), &Default::default());
                let _worker = acquire(ScheduleRequest {
                    pool:"local-worker-swarm".into(), ..Default::default()
                }).unwrap();
                let coordinator = acquire(ScheduleRequest {
                    explicit_model: Some("large".into()), ..Default::default()
                });
                assert_eq!(coordinator.is_some(), allowed, "{mode} {group:?} {loaded}");
                if allowed {
                    // A co-resident coordinator still consumes a physical host slot.
                    let cap = sched.capacity_snapshot(&Default::default());
                    assert_eq!(cap["pools"]["local-worker-swarm"]["free_slots"], 0);
                }
            }
        }
    }

    #[test]
    fn sustainable_concurrency_takes_the_largest_clean_batch() {
        assert_eq!(
            sustainable_concurrency(&[(1, true), (2, true), (4, false), (6, true)]),
            6
        );
        assert_eq!(sustainable_concurrency(&[(2, false), (4, false)]), 0);
        assert_eq!(sustainable_concurrency(&[]), 0);
    }

    #[test]
    fn sweep_prompt_carries_realistic_context_and_a_verifiable_question() {
        let prompt = sweep_prompt(0);
        // ~10K tokens ≈ 40KB of padding: realistic sessions must fit.
        assert!(prompt.len() >= 40_000, "{}", prompt.len());
        assert!(prompt.contains("starting at 17"), "missing verifiable question");
        assert_eq!(prompt, sweep_prompt(0));
        assert!(sweep_prompt(3).contains("starting at 20"));
    }
}

#[cfg(test)]
mod swarm_route_tests {
    use super::*;

    #[test]
    fn worker_floor_protects_short_actions_and_quoted_text() {
        for prompt in ["Fix the typo in the changelog file", "Write a unit test",
                       "Run the formatter", "Calculate the total after a discount",
                       "Read this Python snippet and calculate the result",
                       "GOAL: Update the schema", "Implement a helper", "Use git to list commits"] {
            assert_eq!(worker_floor(prompt, false), "normal", "{prompt}");
        }
        assert_eq!(worker_floor("Uppercase 'fix the file'", false), "trivial");
        assert_eq!(worker_floor("Return the date", true), "normal");
        assert_eq!(worker_floor("Return the date", false), "trivial");
    }

    #[test]
    fn uncertain_worker_reviews_preserve_higher_tiers() {
        assert_eq!(reviewed_tier("trivial", Some("heavy"), "normal"), "heavy");
        assert_eq!(reviewed_tier("extreme", Some("normal"), "normal"), "extreme");
        assert_eq!(reviewed_tier("trivial", None, "normal"), "normal");
        assert_eq!(reviewed_tier("trivial", Some("trivial"), "trivial"), "trivial");
    }
}

#[test]
fn manual_swarm_requires_explicit_models_and_preserves_auto() {
    let mut raw = json!({"routing":{"active_mode":"auto","modes":{}}});
    let base = json!({"pools":{"local-coder":{"models":["main"]}},"placements":[
        {"host":"worker","model":"tiny","backend":"omlx","max_parallel":6,"model_id":"small","memory_gb":1,"context":2048},
        {"host":"worker","model":"main","backend":"omlx","max_parallel":4,"model_id":"large","memory_gb":2,"context":2048}]});
    let mut cfg = base.clone();
    compile(&raw, &mut cfg).unwrap();
    assert!(cfg["pools"]["local-worker-swarm"].is_null());
    let previous = cfg["pools"]["local-worker"].clone();
    for bad in [
        json!({}),
        json!({"models":["absent"]}),
        json!({"models":["tiny"],"limits":{"worker":0}}),
        json!({"models":["tiny"],"thinking":{"fast":1}}),
        json!({"models":["tiny"],"hosts":{"tiny":["unknown"]}}),
    ] {
        raw["routing"]["modes"]["swarm"] = bad;
        assert!(compile(&raw, &mut base.clone()).is_err());
    }
    raw["routing"]["modes"]["swarm"] =
        json!({"models":["tiny"],"limits":{"worker":3},"hosts":{"tiny":["worker"]}});
    let mut cfg = base;
    compile(&raw, &mut cfg).unwrap();
    assert_eq!(cfg["pools"]["local-worker"], previous);
    let p = &cfg["pools"]["local-worker-swarm"];
    assert_eq!(p["thinking_budget"], 0);
    assert_eq!(p["models"], json!(["tiny"]));
    assert_eq!(p["limits"]["worker"], 3);
    assert_eq!(cfg["placements"][0]["max_parallel"], 6);
}
