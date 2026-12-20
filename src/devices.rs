//! A wish list kept outside the runtime config. Only successful enrolment adds a host.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::schema::Site;

#[derive(Serialize, Deserialize, Default)]
struct Device {
    hardware: Option<String>,
    mac: Option<String>,
    pending: Option<Pending>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Pending {
    cluster: PathBuf,
    tag: String,
}

fn path() -> PathBuf {
    crate::proc::home_dir().join(".cuttle/devices.json")
}

fn read() -> Result<BTreeMap<String, Device>> {
    match std::fs::read(path()) {
        Ok(bytes) => {
            Ok(serde_json::from_slice(&bytes).context("Cannot read saved computer plans")?)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

pub fn valid_name(name: &str) -> bool {
    name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn update(change: impl FnOnce(&mut BTreeMap<String, Device>) -> Result<()>) -> Result<()> {
    let path = path();
    std::fs::create_dir_all(path.parent().unwrap())?;
    let _lock = crate::cluster_edit::EditLock::acquire(&path)?;
    let mut devices = read()?;
    change(&mut devices)?;
    crate::harness::write_atomic_text(&path, &serde_json::to_string_pretty(&devices)?)
}

pub fn forget(name: String) -> Result<()> {
    update(|devices| {
        ensure!(devices.remove(&name).is_some(), "No saved plan for {name}");
        Ok(())
    })?;
    println!("Forgot the plan for {name}. Existing connections and transfers already in progress are unchanged.");
    Ok(())
}

pub(crate) fn validate_tag(tag: &str) -> Result<()> {
    ensure!(
        tag.len() <= 128
            && tag.starts_with(|c: char| c.is_ascii_alphanumeric())
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            && !tag.ends_with(':')
            && tag.matches(':').count() <= 1
            && crate::probe::chat_candidate(tag),
        "Use an Ollama chat model tag such as qwen2.5:7b"
    );
    Ok(())
}

pub fn remember(
    name: String,
    hardware: Option<String>,
    mac: Option<String>,
    ollama: Option<String>,
    cluster: Option<PathBuf>,
) -> Result<()> {
    ensure!(
        valid_name(&name),
        "Use a computer name like game-pc (letters, digits, hyphen or underscore)"
    );
    if let Some(addr) = &mac {
        packet(addr)?;
    }
    if let Some(text) = &hardware {
        ensure!(
            !text.chars().any(char::is_control),
            "Use a single line for hardware"
        );
    }
    let pending = if let Some(tag) = ollama {
        validate_tag(&tag)?;
        let cluster = cluster
            .or_else(crate::daemon::resolve_cluster_path)
            .context("Run cuttle setup on the coordinator before queuing a model")?
            .canonicalize()?;
        let site = crate::schema::load_and_validate(&cluster)?;
        if let Some(host) = site.get("hosts").and_then(|h| h.get(&name)) {
            ensure!(
                host.get("agent_url").is_some(),
                "Use cuttle setup --host {name} for this host"
            );
        }
        Some(Pending { cluster, tag })
    } else {
        None
    };
    update(|devices| {
        let d = devices.entry(name.clone()).or_default();
        if hardware.is_some() {
            d.hardware = hardware;
        }
        if mac.is_some() {
            d.mac = mac;
        }
        if pending.is_some() {
            d.pending = pending.clone();
        }
        Ok(())
    })?;
    println!("Saved {name}. Power it on and connect it to the same home network by Wi-Fi or Ethernet. For first pairing run `cuttle node add --name {name}` on the coordinator.");
    if let Some(p) = pending {
        println!("Queued {} for the enrolled worker. Start Ollama there and keep the coordinator running. Cancel pending work with `cuttle node forget {name}`.",p.tag);
    }
    Ok(())
}

fn packet(mac: &str) -> Result<[u8; 102]> {
    let raw = hex::decode(mac.replace(['-', ':'], ""))
        .context("Expected a MAC such as 02:00:00:00:00:01")?;
    ensure!(
        raw.len() == 6 && raw[0] & 1 == 0 && raw.iter().any(|b| *b != 0),
        "Expected a six-byte unicast MAC address"
    );
    let mut packet = [255u8; 102];
    for chunk in packet[6..].as_chunks_mut::<6>().0 {
        chunk.copy_from_slice(&raw);
    }
    Ok(packet)
}

pub fn wake(name: &str) -> Result<()> {
    let devices = read()?;
    let mac = devices
        .get(name)
        .and_then(|d| d.mac.as_deref())
        .context("Save this machine's MAC with cuttle node plan NAME --mac MAC first")?;
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
    socket.set_broadcast(true)?;
    socket.send_to(&packet(mac)?, "255.255.255.255:9")?;
    println!("Wake packet sent for {name}. The computer must support Wake-on-LAN and be connected to this network. Check with `cuttle node ls`.");
    Ok(())
}

pub async fn list(site: Option<&Site>) -> Result<Vec<Value>> {
    let mut devices = read()?;
    let mut enrolled = BTreeMap::new();
    if let Some(hosts) = site.and_then(Site::hosts_map) {
        for (k, v) in hosts {
            if let (Some(name), Some(url)) =
                (k.as_str(), v.get("agent_url").and_then(|u| u.as_str()))
            {
                let device = devices.entry(name.to_string()).or_default();
                let os = v.get("os").and_then(|o| o.as_str()).unwrap_or_default();
                if let Some(mem) = v.get("memory_gb").and_then(|m| m.as_f64()) {
                    device.hardware = Some(format!("{os} {mem:.1} GB RAM"));
                }
                enrolled.insert(name, url);
            }
        }
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let checks = devices.into_iter().map(|(name, device)| {
        let url = enrolled.get(name.as_str()).copied();
        let client = &client;
        async move {
            let state = match url {
                Some(base) => {
                    let url = format!("{}/healthz", base.trim_end_matches('/'));
                    if client
                        .get(url)
                        .send()
                        .await
                        .is_ok_and(|r| r.status().is_success())
                    {
                        "agent online"
                    } else {
                        "unreachable"
                    }
                }
                None => "awaiting pairing",
            };
            json!({
                "name": name,
                "hardware": device.hardware,
                "state": state,
                "wake_configured": device.mac.is_some(),
                "pending": device.pending.map(|p| p.tag),
            })
        }
    });
    Ok(futures_util::future::join_all(checks).await)
}

pub async fn print(site: Option<&Site>) -> Result<()> {
    for device in list(site).await? {
        println!(
            "  {:<16} {}  {}{}",
            device["name"].as_str().unwrap_or_default(),
            device["state"].as_str().unwrap_or_default(),
            device["hardware"].as_str().unwrap_or_default(),
            device["pending"]
                .as_str()
                .map(|t| format!(" · queued {t}"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

// A pending request grants permission for one worker and one model on one cluster.
// Do not hold either the config lock or the plan lock during the transfer.
async fn deliver(cluster: &Path, name: &str, pending: &Pending) -> Result<()> {
    use crate::model_get::{self, ApplyOptions, HubConfig, PlanOptions, TargetEngine};
    validate_tag(&pending.tag)?;
    let site = crate::schema::load_and_validate(cluster)?;
    let Some(url) = site
        .get("hosts")
        .and_then(|h| h.get(name)?.get("agent_url")?.as_str())
    else {
        return Ok(());
    };
    let Some(agent) = crate::nodes::load_enrolled_agents()?.remove(name) else {
        anyhow::bail!("Missing worker credentials. Pair {name} again.");
    };
    ensure!(
        agent.agent_url.trim_end_matches('/') == url.trim_end_matches('/'),
        "Worker changed. Pair {name} again."
    );
    ensure!(
        site.get("hosts")
            .and_then(|h| h.get(name)?.get("backend")?.as_mapping())
            .is_some_and(|m| m
                .keys()
                .filter_map(|k| k.as_str())
                .any(|k| crate::probe::backend_kind(k) == "ollama")),
        "Start Ollama on {name} and run cuttle node probe"
    );
    let cfg = HubConfig {
        offline: true,
        ..Default::default()
    };
    let client = model_get::hub_http_client(&cfg)?;
    let model = model_get::resolve_model(
        &client,
        &cfg,
        &format!("ollama:{}", pending.tag),
        None,
        Some(TargetEngine::Ollama),
    )
    .await?;
    let tier = site
        .get("routing")
        .and_then(|r| r.get("policy")?.get("default_tier")?.as_str())
        .unwrap_or("normal");
    let plan = model_get::build_install_plan(
        &cfg,
        &model,
        Some(&site),
        &PlanOptions {
            target_host: Some(name.into()),
            engine: Some(TargetEngine::Ollama),
            tier: Some(tier.into()),
            ..Default::default()
        },
    )?;
    ensure!(
        !plan.is_embedding && !plan.target_host_is_local && plan.target_host == name,
        "Expected a worker chat model"
    );
    let download = crate::agent::pull_worker_model(&agent, &plan, true).await?;
    let current = read()?.remove(name).and_then(|d| d.pending);
    if current.as_ref() != Some(pending) {
        return Ok(());
    }
    let latest = crate::schema::load_and_validate(cluster)?;
    ensure!(
        latest
            .get("hosts")
            .and_then(|h| h.get(name)?.get("agent_url")?.as_str())
            == Some(url),
        "Worker changed during transfer"
    );
    model_get::place_and_apply(
        &cfg,
        &plan,
        &download,
        cluster,
        &ApplyOptions {
            render: false,
            ..Default::default()
        },
    )
    .await?;
    let report = crate::apply::apply_rendered_cluster(cluster).await?;
    ensure!(
        report.controller_reloaded && report.router_reloaded,
        "Assignment saved but reload failed (controller {:?}, router {:?}). Run cuttle apply.",
        report.controller_http_status, report.router_http_status
    );
    ensure!(
        !report.litellm_restart_failed,
        "Could not restart LiteLLM. Run cuttle apply."
    );
    update(|devices| {
        if let Some(device) = devices.get_mut(name) {
            if device.pending.as_ref() == Some(pending) {
                device.pending = None;
            }
        }
        Ok(())
    })
}

pub async fn reconcile(cluster: &Path) -> Result<()> {
    let devices = read()?;
    if !devices.values().any(|d| d.pending.is_some()) {
        return Ok(());
    }
    let cluster = cluster.canonicalize()?;
    let mut failures = Vec::new();
    for (name, device) in devices {
        if let Some(job) = device.pending.filter(|p| p.cluster == cluster) {
            if let Err(e) = deliver(&cluster, &name, &job).await {
                failures.push(format!("{name} remains queued. {e:#}"));
            }
        }
    }
    if !failures.is_empty() {
        bail!("{}", failures.join("\n"));
    }
    Ok(())
}

pub(crate) async fn watch(cluster: PathBuf) {
    let mut delay = 15;
    loop {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        match reconcile(&cluster).await {
            Ok(()) => delay = 15,
            Err(e) => {
                delay = (delay * 2).min(300);
                eprintln!("Pending worker download will retry in {delay}s. {e:#}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wake_packet_contains_six_sync_bytes_and_sixteen_mac_copies() {
        let packet = super::packet("02-00-00-00-ab-cd").unwrap();
        assert_eq!(&packet[..6], &[255; 6]);
        assert!(packet[6..]
            .as_chunks::<6>()
            .0
            .iter()
            .all(|c| *c == [2, 0, 0, 0, 171, 205]));
        assert!(super::packet("00:00:00:00:00:00").is_err());
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    use axum::{http::HeaderMap, routing::post, Json, Router};

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn reliability_restarted_delivery_uses_persisted_agent_credentials() {
        let home = crate::daemon::master_key_tests::setup_env();
        let cluster = home.dir.path().join("cluster.yaml");
        std::fs::write(&cluster, r#"version: 2
name: fixture
hosts:
  seed:
    os: linux
    memory_gb: 16
    backend:
      ollama: {gateway_url: "http://127.0.0.1:1/v1"}
models:
  chat:
    memory_gb: 1
    placements: [{host: seed, backend: ollama, model_id: chat}]
routing:
  tiers: {normal: [chat]}
"#).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let agent = Router::new().route("/models/pull", post(move |h: HeaderMap, Json(b): Json<Value>| async move {
            tx.send((h, b)).await.unwrap();
            Json(json!({"model":"fixture:1b","verified":true,"context":4096,"total_bytes":100}))
        }));
        tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
        let body = json!({
            "name":"test-worker","token":crate::nodes::issue_join_token(300).unwrap(),
            "advertise_url":address,"agent_token":"agent-only",
            "entry":{"os":"linux","memory_gb":32,"backend":{"ollama":{"gateway_url":"http://127.0.0.1:1/v1"}}}
        });
        let (code, response) = crate::nodes::handle_join(&cluster, &body, |_| async { true }).await;
        assert_eq!(code, 200, "{response}");
        drop(body);
        // No in-memory state from enrollment. The assignment is withdrawn
        // before publication so this exercises only the offline delivery path.
        let pending = Pending { cluster:cluster.clone(), tag:"fixture:1b".to_owned() };
        deliver(&cluster, "test-worker", &pending).await.unwrap();
        let (headers, request) = rx.try_recv().unwrap();
        assert_eq!(headers["x-cuttle-token"], "agent-only");
        assert!(!headers.contains_key("authorization"));
        assert!(!headers.contains_key("x-api-key"));
        assert_eq!(request["node"], "test-worker");
        assert_eq!(request["model"], "fixture:1b");
    }
}
