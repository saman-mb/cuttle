use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, ValueEnum};
use serde_json::{json, Value};

use super::devices;
use crate::{
    daemon,
    schema::{self, Site},
};

#[derive(Clone, Copy, ValueEnum)]
enum UseCase {
    General,
    Coding,
    Reasoning,
}

#[derive(Args)]
pub struct SetupArgs {
    /// Primary workload for a new model
    #[arg(long, value_enum, default_value = "general")]
    use_case: UseCase,
    /// Override the recommended model with an Ollama tag or Hugging Face repo
    #[arg(long)]
    model: Option<String>,
    /// Provision a specific enrolled machine
    #[arg(long)]
    host: Option<String>,
    /// Save a computer for later pairing (repeatable)
    #[arg(long)]
    later: Vec<String>,
    /// Preview the plan without starting services or writing anything
    #[arg(long)]
    dry_run: bool,
    /// Machine-readable preview
    #[arg(long, requires = "dry_run")]
    json: bool,
    /// Approve the displayed setup, including any model download
    #[arg(short, long)]
    yes: bool,
    /// Skip installing the login service
    #[arg(long)]
    no_daemon: bool,
    #[arg(long)]
    cluster: Option<PathBuf>,
}

fn recommended(use_case: UseCase, memory: f64, ollama: bool) -> Result<String> {
    // Leave room for the OS, engine and context. The installer rechecks actual sizes.
    ensure!(
        memory >= 4.0,
        "Insufficient or unknown memory. Choose an existing model or run setup on another machine."
    );
    let size = if memory >= 32. {
        "14"
    } else if memory >= 16. {
        "7"
    } else {
        "1.5"
    };
    let (tag, org, repo) = match use_case {
        UseCase::General => ("qwen2.5", "Qwen", "Qwen2.5"),
        UseCase::Coding => ("qwen2.5-coder", "Qwen", "Qwen2.5-Coder"),
        UseCase::Reasoning => ("deepseek-r1", "bartowski", "DeepSeek-R1-Distill-Qwen"),
    };
    if ollama {
        return Ok(format!("ollama:{tag}:{size}b"));
    }
    let suffix = if matches!(use_case, UseCase::Reasoning) {
        ""
    } else {
        "-Instruct"
    };
    Ok(format!("{org}/{repo}-{size}B{suffix}-GGUF"))
}

fn usable_model(site: &Site, host: Option<&str>, devices: &[Value]) -> Option<String> {
    let tiers = site.get("routing")?.get("tiers")?.as_mapping()?;
    tiers
        .values()
        .filter_map(|v| v.as_sequence())
        .flatten()
        .filter_map(|v| v.as_str())
        .find(|name| {
            if !crate::probe::chat_candidate(name) {
                return false;
            }
            let Some(model) = site.get("models").and_then(|m| m.get(*name)) else {
                return false;
            };
            model.get("embedding").and_then(|v| v.as_bool()) != Some(true) && {
                let placements = site.placements(name);
                (host.is_none() && placements.is_empty())
                    || placements.iter().any(|p| {
                        let placed = p.get("host").and_then(|v| v.as_str());
                        host.is_none_or(|h| placed == Some(h))
                            && !devices.iter().any(|d| {
                                d["name"].as_str() == placed && d["state"] == "unreachable"
                            })
                    })
            }
        })
        .map(str::to_owned)
}

fn confirm(yes: bool) -> Result<()> {
    if yes {
        return Ok(());
    }
    ensure!(
        std::io::stdin().is_terminal(),
        "Review with --dry-run and use --yes to proceed"
    );
    print!("Apply this plan? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    ensure!(
        matches!(line.trim().to_ascii_lowercase().as_str(), "yes" | "y"),
        "Cancelled. Nothing changed."
    );
    Ok(())
}

fn waiting_worker(
    name: &str,
    device: &Value,
    path: &Path,
    model: Option<&str>,
    as_json: bool,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    let state = &device["state"];
    let tag = model
        .map(|id| {
            id.strip_prefix("ollama:")
                .context("Only ollama:TAG can be queued for a disconnected worker")
        })
        .transpose()?;
    if let Some(tag) = tag {
        devices::validate_tag(tag)?;
    }
    if as_json {
        println!(
            "{}",
            json!({"target":name,"waiting":state,"ready":false,"download":null,"queue":tag,"devices":[device]})
        );
        return Ok(());
    }
    println!(
        "{name} is {}. Power it on and connect it to the home network.",
        state.as_str().unwrap_or_default()
    );
    if state == "awaiting pairing" {
        println!("Run `cuttle node add --name {name}` when ready.");
    } else {
        println!("Check the worker agent and run `cuttle netcheck`.");
    }
    if let Some(tag) = tag {
        println!("Queue {tag} for download when {name} connects to the running coordinator.");
        if !dry_run {
            confirm(yes)?;
            devices::remember(
                name.to_owned(),
                None,
                None,
                Some(tag.to_owned()),
                Some(path.to_owned()),
            )?;
        }
    } else if !dry_run {
        bail!("Retry setup when the worker is online, or specify --model ollama:TAG to queue a download.");
    }
    Ok(())
}

async fn execute(args: SetupArgs) -> Result<()> {
    for name in &args.later {
        ensure!(devices::valid_name(name), "Invalid computer name {name}");
    }
    let path = args
        .cluster
        .or_else(daemon::resolve_cluster_path)
        .unwrap_or_else(daemon::default_cluster_path);
    let fresh = !path.try_exists()?;
    let (site, has_engine) = if fresh {
        ensure!(
            args.host.is_none(),
            "Start the coordinator first, then add a machine using cuttle node add"
        );
        ensure!(
            crate::agent::load_node_enrollment().is_none(),
            "This machine is already a worker. Run setup on the coordinator or use cuttle status."
        );
        let info = crate::probe::probe().await;
        let raw = crate::probe::local_starter(&info, false);
        let value = serde_yaml_ng::to_value(raw)?;
        (Site::from_value(&path, value)?, !info.backends.is_empty())
    } else {
        (schema::load_and_validate(&path)?, true)
    };
    let mut devices = devices::list(Some(&site)).await?;
    devices.retain(|d| {
        let Some(name) = d["name"].as_str() else {
            return false;
        };
        !site.get("hosts").is_some_and(|h| h.get(name).is_some())
            || d["state"] != "awaiting pairing"
    });
    for name in &args.later {
        ensure!(
            !site.get("hosts").is_some_and(|h| h.get(name).is_some()),
            "{name} is already in this cluster. Use --host {name}."
        );
        if !devices.iter().any(|d| d["name"] == *name) {
            devices.push(json!({"name":name,"state":"awaiting pairing"}));
        }
    }
    let host = args.host.as_deref();
    if let Some(name) = host {
        if let Some(device) = devices
            .iter()
            .find(|d| d["name"] == name && d["state"] != "agent online")
        {
            return waiting_worker(
                name,
                device,
                &path,
                args.model.as_deref(),
                args.json,
                args.dry_run,
                args.yes,
            );
        }
        ensure!(
            site.get("hosts").is_some_and(|h| h.get(name).is_some()),
            "Unknown host {name}. Use cuttle node plan NAME or cuttle node add --name NAME."
        );
    }
    let existing = usable_model(&site, host, &devices);
    let hardware = crate::fit::cluster_hosts_from_site(&site);
    let mut download = args.model.clone();
    if let Some(id) = download.as_deref() {
        ensure!(
            crate::probe::chat_candidate(id),
            "Setup requires a chat model. Use cuttle model get for embedding models."
        );
    }
    let mut target = host.map(str::to_owned);
    if download.is_none() && existing.is_none() {
        let machine = hardware
            .iter()
            .filter(|h| host.is_none_or(|n| h.name == n))
            .filter(|h| {
                !devices
                    .iter()
                    .any(|d| d["name"] == h.name && d["state"] == "unreachable")
            })
            .filter(|h| {
                (h.backends
                    .iter()
                    .any(|b| crate::probe::backend_kind(b) == "ollama")
                    && devices
                        .iter()
                        .any(|d| d["name"] == h.name && d["state"] == "agent online"))
                    || crate::model_get::host_is_local_in_site(&site, &h.name)
            })
            .max_by(|a, b| {
                a.effective_ceiling_gb()
                    .total_cmp(&b.effective_ceiling_gb())
            })
            .context(
                "No suitable online host. Power it on, start Ollama and run cuttle node probe.",
            )?;
        let mem = machine.effective_ceiling_gb();
        download = Some(recommended(
            args.use_case,
            mem,
            machine
                .backends
                .iter()
                .any(|b| crate::probe::backend_kind(b) == "ollama"),
        )?);
        target = Some(machine.name.clone());
    }
    let tier = site
        .get("routing")
        .and_then(|r| r.get("policy"))
        .and_then(|p| p.get("default_tier"))
        .and_then(|t| t.as_str())
        .unwrap_or("normal");
    let inventory: Vec<_> = hardware
        .iter()
        .map(|h| {
            json!({
                "name":h.name, "os":h.os,"memory_gb":h.memory_gb, "gpu_vram_gb":h.gpu_vram_gb,
                "ceiling_gb":h.effective_ceiling_gb(),"backends":h.backends
            })
        })
        .collect();
    let stats = crate::router::telemetry::load_persisted_stats();
    let priors = crate::fit::day1_tps_priors(&site, stats.as_ref(), crate::fit::DEFAULT_MIN_MEASURED_SAMPLES);
    let mut candidates = Vec::new();
    for p in &priors {
        let Some(host) = hardware.iter().find(|h| h.name == p.host) else { continue };
        let Some(size) = site.raw["models"][&p.model]["memory_gb"].as_f64() else { continue };
        let remaining = host.effective_ceiling_gb() - size;
        if remaining <= 0.0 || devices.iter().any(|d| d["name"]==p.host && d["state"]=="unreachable") {
            continue;
        }
        let (source,tps) = match &p.status {
            crate::fit::TpsPriorStatus::Measured { tps, .. } => ("measured", Some(*tps)),
            crate::fit::TpsPriorStatus::Estimated { tps, .. } => ("estimated", Some(*tps)),
            _ => ("unknown", None),
        };
        candidates.push(json!({"model":p.model,"host":p.host,"backend":p.backend,
            "remaining_before_cache_gb":remaining,"source":source,"tokens_per_second":tps}));
    }
    candidates.sort_by(|a,b| {
        let score = |v:&Value| (v["source"]=="measured", v["tokens_per_second"].as_f64().unwrap_or_default());
        score(b).partial_cmp(&score(a)).unwrap_or(std::cmp::Ordering::Equal)
    });
    let plan = json!({"worker_candidates":candidates,"inventory":inventory,"hosts":hardware.len(),"devices":devices,"download":download,"target":target,"existing":existing,"tier":tier,"ready":false,"cluster":path});
    if args.json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(());
    }
    println!("Coordinator configuration  {}", path.display());
    for h in &hardware {
        println!(
            "  {} · {} · {:.1} GB RAM{}",
            h.name,
            h.os,
            h.memory_gb,
            h.gpu_vram_gb
                .map(|v| format!(" · {v:.1} GB dedicated VRAM"))
                .unwrap_or_default()
        );
    }
    for d in &devices {
        let name = d["name"].as_str().unwrap_or_default();
        println!("  {name} · {}", d["state"].as_str().unwrap_or_default());
        if d["state"] == "awaiting pairing" {
            println!(
                "    Connect to the same Wi-Fi or Ethernet, then run cuttle node add --name {name}"
            );
        }
    }
    if let Some(id) = &download {
        println!(
            "  Download {id} on {} for tier {tier}",
            target.as_deref().unwrap_or("the best compatible host")
        );
        if !has_engine {
            println!("  Install llama.cpp if needed for GGUF weights");
        }
    } else if let Some(id) = existing {
        println!("  Reuse configured models including {id}");
    }
    println!(
        "  Start Cuttle, install missing LiteLLM via uv and verify a completion through auto."
    );
    if !args.no_daemon {
        println!("  Enable the coordinator service at login.");
    }
    if args.dry_run {
        return Ok(());
    }
    confirm(args.yes)?;
    for name in args.later {
        devices::remember(name, None, None, None, None)?;
    }
    if fresh && has_engine {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::cluster_edit::apply_yaml_value(
            &path,
            site.raw.clone(),
            "Initialise detected models",
        )?;
    }
    if let Some(id) = download {
        let status = super::model::cmd_model_get(
            &id,
            target.as_deref(),
            None,
            None,
            None,
            None,
            Some(tier),
            true,
            false,
            false,
            false,
            Some(path.clone()),
        )
        .await;
        ensure!(
            status == 0,
            "Model installation incomplete. Retry setup after correcting the reported problem."
        );
    }
    ensure!(
        super::up::cmd_up(
            false,
            args.no_daemon,
            false,
            false,
            false,
            Some(path.clone())
        )
        .await
            == 0,
        "Startup incomplete. Run cuttle doctor and retry setup."
    );
    ensure!(completion(&path, host, false, false).await?, "Host verification failed");
    println!(
        "Connect coding clients with `cuttle connect`. Add a machine later with `cuttle node add`."
    );
    Ok(())
}

pub async fn run(args: SetupArgs) -> i32 {
    match execute(args).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Setup incomplete. {e:#}");
            1
        }
    }
}

fn chat_for_host<'a>(site: &Site, cfg: &'a Value, host: &str) -> Result<&'a str> {
    ensure!(
        site.get("hosts").and_then(|h| h.get(host)).is_some(),
        "Unknown host {host}"
    );
    // Use the same resolved placements as the scheduler (including selectors).
    // Prefer a small chat model so a readiness check does not pull in a large one.
    cfg["placements"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let name = p["model"].as_str()?;
            let native = p["model_id"].as_str()?;
            let model = site.get("models")?.get(name)?;
            if p["host"] != host
                || name == "auto"
                || name.starts_with("pool/")
                || !crate::probe::chat_candidate(name)
                || !crate::probe::chat_candidate(native)
                || model.get("embedding").and_then(|v| v.as_bool()) == Some(true)
                || !p["gateway_url"]
                    .as_str()
                    .is_some_and(crate::render::host_is_local)
            {
                return None;
            }
            let size = p["memory_gb"]
                .as_f64()
                .filter(|n| *n > 0.)
                .unwrap_or(f64::INFINITY);
            Some((size, name))
        })
        .min_by(|(a, _), (b, _)| a.total_cmp(b))
        .map(|(_, name)| name)
        .with_context(|| format!("No scheduled chat model with a direct engine on {host}"))
}

async fn probe(
    client: &reqwest::Client,
    site: &Site,
    endpoint: &str,
    target: Option<(&str, &str)>,
) -> Result<Value> {
    let mut request = crate::credentials::gateway(client.post(endpoint), site);
    let requested = if let Some((host, model)) = target {
        request = request.header("x-cuttle-require-host", host);
        model
    } else {
        "auto"
    };
    let response = request
        .json(&json!({
            "model": requested, "messages": [{"role":"user","content":"Reply OK."}],
            "max_tokens": 64, "stream": false
        }))
        .send()
        .await
        .map_err(|_| {
            anyhow::anyhow!("Gateway unreachable. Check cuttle status and cuttle netcheck")
        })?;
    ensure!(
        response.status().is_success(),
        "Gateway returned {}. Check cuttle doctor and the selected placement.",
        response.status()
    );
    let header = |key: &str| {
        let mut values = response.headers().get_all(key).iter();
        let value = values.next()?.to_str().ok()?.trim();
        (!value.is_empty() && !value.contains(',') && values.next().is_none())
            .then(|| value.to_owned())
    };
    let model = header("x-served-model")
        .filter(|s| crate::probe::chat_candidate(s) && s != "auto")
        .context("Gateway did not identify a serving model")?;
    let host = header("x-cuttle-host");
    if let Some((expected, alias)) = target {
        ensure!(
            host.as_deref() == Some(expected),
            "Gateway did not prove inference on {expected}"
        );
        ensure!(
            model == alias,
            "Gateway did not serve the requested model {alias}"
        );
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Invalid completion response"))?;
    ensure!(
        crate::model_get::probe_preview(&body, false).is_some(),
        "No text returned by {model}. Check its chat template and context."
    );
    Ok(json!({"ready":true,"model":model,"host":host,"endpoint":endpoint}))
}

async fn completion(path: &Path, host: Option<&str>, all: bool, as_json: bool) -> Result<bool> {
    let site = schema::load_and_validate(path)?;
    let endpoint = format!("{}/chat/completions", crate::harness::gateway_v1_url(&site));
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .build()?;
    let report =
        if host.is_some() || all {
            let mut hosts = if let Some(name) = host {
                vec![name]
            } else {
                site.hosts_map()
                    .context("No configured hosts")?
                    .keys()
                    .filter_map(|v| v.as_str())
                    .collect()
            };
            ensure!(!hosts.is_empty(), "No configured hosts");
            hosts.sort_unstable();
            let cfg = crate::router::routing_config(&site);
            let mut results = Vec::new();
            for name in hosts {
                let result = match chat_for_host(&site, &cfg, name) {
                    Ok(model) => probe(&client, &site, &endpoint, Some((name, model))).await,
                    Err(e) => Err(e),
                };
                results.push(result.unwrap_or_else(
                    |e| json!({"host":name,"ready":false,"error":format!("{e:#}")}),
                ));
            }
            if all {
                json!({"ready":results.iter().all(|v|v["ready"]==true),"hosts":results})
            } else {
                results.remove(0)
            }
        } else {
            probe(&client, &site, &endpoint, None).await?
        };
    if as_json {
        println!("{report}");
    } else {
        for item in report["hosts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(&report))
        {
            let who = item["host"]
                .as_str()
                .map(|h| format!(" on {h}"))
                .unwrap_or_default();
            if let Some(err) = item["error"].as_str() {
                eprintln!("Verification failed{who}. {err}");
            } else {
                let kind = if host.is_none() && !all { "auto " } else { "" };
                println!(
                    "Verified {kind}completion · {}{who}",
                    item["model"].as_str().unwrap_or_default()
                );
            }
        }
    }
    Ok(report["ready"] == true)
}

pub async fn verify(
    cluster: Option<PathBuf>,
    host: Option<String>,
    all: bool,
    as_json: bool,
) -> i32 {
    let path = cluster
        .or_else(daemon::resolve_cluster_path)
        .unwrap_or_else(daemon::default_cluster_path);
    match completion(&path, host.as_deref(), all, as_json).await {
        Ok(ready) => i32::from(!ready),
        Err(e) => {
            if as_json {
                println!("{}", json!({"ready":false,"error":format!("{e:#}")}));
            } else {
                eprintln!("Verification failed. {e:#}");
            }
            1
        }
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;
    use axum::{http::{HeaderMap, StatusCode}, routing::post, Json, Router};

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn verify_uses_distinct_router_and_gateway_credentials() {
        let home = crate::daemon::master_key_tests::setup_env();
        crate::daemon::master_key_tests::write_key_file(home.dir.path(), "gateway-test");
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let app = Router::new().route("/v1/chat/completions", post(|h: HeaderMap| async move {
            if h.get("x-api-key").is_none_or(|v| v != "router-test")
                || h.get("authorization").is_none_or(|v| v != "Bearer gateway-test") {
                return Err(StatusCode::UNAUTHORIZED);
            }
            Ok(([("x-served-model", "test-chat")], Json(json!({"choices":[{"message":{"content":"OK"}}]}))))
        }));
        tokio::spawn(async move { axum::serve(server, app).await.unwrap() });
        let path = home.dir.path().join("cluster.yaml");
        let write = |key| std::fs::write(&path, format!(
            "version: 2\nname: fixture\ngateway:\n  port: {port}\n\
hosts:\n  local:\n    os: linux\n    memory_gb: 16\n    backend:\n      ollama: {{gateway_url: 'http://127.0.0.1:1234/v1'}}\n\
models:\n  test-chat:\n    memory_gb: 1\n    placements: [{{host: local, backend: ollama, model_id: test-chat}}]\n\
routing:\n  api_key: {key}\n  tiers: {{normal: [test-chat]}}\n"
        )).unwrap();
        write("old");
        let err = completion(&path, None, false, true).await.unwrap_err();
        assert!(err.to_string().contains("401"), "{err:#}");
        write("router-test");
        completion(&path, None, false, true).await.unwrap();
    }
}
