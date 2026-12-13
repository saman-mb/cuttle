//! Node/join/host family: pairing codes, worker enrollment, join handshake,
//! node listing/removal/probing, and `cuttle host add`.

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use crate::agent::{
    default_node_name, ensure_dialback_listener, generate_agent_token, install_agent_service,
    join_with_agent_token, load_node_enrollment, save_node_enrollment, save_slice,
    NodeEnrollment,
};
use crate::cluster_edit::{add_host, set_host_hardware};
use crate::daemon::{cluster_ports, resolve_cluster_path};
use crate::discovery::{resolve_coordinator, validate_join_secret, DiscoveryConfig};
use crate::nodes::{issue_join_code, probe_enrolled_nodes, remove_node, ProbeSyncResult};
use crate::schema::load_and_validate;

use super::{site_or_default, Apply, print_change, NodeCmd};

fn advertise_base() -> String {
    if let Ok(out) = Command::new("tailscale").args(["ip", "-4"]).output() {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(ip) = txt.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
                return format!("http://{ip}");
            }
        }
    }
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("10.255.255.255:1").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                return format!("http://{}", addr.ip());
            }
        }
    }
    "http://127.0.0.1".to_string()
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_host_add(
    name: &str,
    url: &str,
    backend: &str,
    memory_gb: f64,
    ceiling_gb: Option<f64>,
    os: Option<&str>,
    api_key: Option<&str>,
    launcher: Option<&str>,
    kind: Option<&str>,
    command: Option<&str>,
    port: Option<u64>,
    readiness_path: Option<&str>,
    chip: Option<&str>,
    gpu: Option<&str>,
    memory_bandwidth_gbps: Option<f64>,
    hardware_profile: Option<&str>,
    explicit: Option<PathBuf>,
) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let detected_os = crate::probe::detect_os();
    let local = url.contains("127.0.0.1") || url.contains("localhost");
    let os = match os {
        Some(os) => os.to_string(),
        None if local => detected_os,
        None => {
            eprintln!(
                "error: --os is required for a remote host ({url}) — the local machine's \
                 '{detected_os}' is almost certainly not it"
            );
            return 1;
        }
    };
    match add_host(
        &path,
        name,
        &os,
        memory_gb,
        ceiling_gb,
        backend,
        url,
        api_key,
        launcher,
        kind,
        command,
        port,
        readiness_path,
    ) {
        Ok(mut change) => {
            if chip.is_some()
                || gpu.is_some()
                || memory_bandwidth_gbps.is_some()
                || hardware_profile.is_some()
            {
                match set_host_hardware(
                    &path,
                    name,
                    chip,
                    gpu,
                    memory_bandwidth_gbps,
                    hardware_profile,
                ) {
                    Ok(hw_change) => change.summary = format!("{}; {}", change.summary, hw_change.summary),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                }
            }
            print_change(change, Apply::Restart);
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
pub(crate) async fn sync_enrolled_nodes_via_controller_or_local(
    cluster: &Path,
    controller_port: u16,
    target_node: Option<&str>,
) -> Option<ProbeSyncResult> {
    if let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
    {
        let url = match target_node {
            Some(n) => format!(
                "http://127.0.0.1:{controller_port}/nodes/probe?node={}",
                urlencoding::encode(n)
            ),
            None => format!("http://127.0.0.1:{controller_port}/nodes/probe"),
        };
        if let Ok(resp) = client.post(&url).send().await {
            if resp.status().is_success() {
                if let Ok(parsed) = resp.json::<ProbeSyncResult>().await {
                    return Some(parsed);
                }
            }
        }
    }
    probe_enrolled_nodes(cluster, target_node).await.ok()
}

/// Join-time version handshake + binary bootstrap lines (issue #56), as pure
/// decision rendering: compares the coordinator's `cuttle_version` from the
/// 200 join payload against `local_version`. The actual bootstrap download
/// runs via `crate::agent::bootstrap_worker_binary` and is exercised
/// integration-only.
fn join_post_payload_lines(
    payload: &Value,
    local_version: &str,
    no_bootstrap: bool,
) -> Vec<String> {
    let coord = payload
        .get("cuttle_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let action =
        crate::agent::bootstrap_decision(local_version, coord, no_bootstrap, false);
    crate::agent::render_bootstrap_action(&action)
}
/// Announce the join-time version handshake and binary bootstrap (issue #56).
/// The join already succeeded and enrollment is saved, so every path here
/// warns on stderr and never fails the join. `version_handshake` prints its
/// own mismatch warning; the bootstrap action lines follow, stderr-only so
/// any machine-readable join output stays clean.
pub(crate) async fn announce_join_handshake(payload: &Value) {
    crate::agent::version_handshake(payload, crate::upgrade::VERSION);
    let coord = payload
        .get("cuttle_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let no_bootstrap = std::env::var("CUTTLE_NO_BOOTSTRAP")
        .ok()
        .is_some_and(|v| v.trim() == "1");
    if no_bootstrap {
        // Same lines `bootstrap_worker_binary` would render for a skip; the
        // opt-out short-circuits before any exe inspection or download.
        for line in join_post_payload_lines(payload, crate::upgrade::VERSION, true) {
            eprintln!("{line}");
        }
        return;
    }
    let exe = std::env::current_exe().unwrap_or_default();
    match crate::agent::bootstrap_worker_binary(&exe, coord).await {
        Ok(action) => {
            for line in crate::agent::render_bootstrap_action(&action) {
                eprintln!("{line}");
            }
        }
        Err(e) => eprintln!(
            "warning: binary bootstrap failed ({e}) — join succeeded; \
             run `cuttle upgrade` to align with the coordinator"
        ),
    }
}
pub(crate) async fn cmd_join(
    raw_code: &str,
    name: Option<String>,
    port: u16,
    coordinator: Option<String>,
    host: &str,
    no_prompt: bool,
    no_service: bool,
) -> i32 {
    let secret = match validate_join_secret(raw_code) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let node_name = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(default_node_name);

    let cfg = DiscoveryConfig {
        allow_prompt: !no_prompt,
        explicit_url: coordinator,
        ..DiscoveryConfig::default()
    };

    let candidates = match resolve_coordinator(&cfg).await {
        Ok(c) if !c.is_empty() => c,
        Ok(_) => {
            eprintln!("error: no coordinator found");
            return 1;
        }
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let agent_token = load_node_enrollment()
        .map(|e| e.agent_token)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(generate_agent_token);

    let dialback_guard = match ensure_dialback_listener(host, port, &agent_token).await {
        Ok(g) => g,
        Err(e) => {
            eprintln!(
                "error: cannot bind local dial-back listener on {host}:{port}: {e} (try `--port <other>`)"
            );
            return 1;
        }
    };

    let mut last_err: Option<String> = None;
    for cand in &candidates {
        match join_with_agent_token(&cand.url, &secret, &node_name, port, Some(&agent_token)).await
        {
            Ok((200, payload, advertise))
                if payload.get("slice").is_some_and(|s| !s.is_null()) =>
            {
                if let Err(e) = save_slice(&payload["slice"]) {
                    eprintln!("error saving slice: {e}");
                    return 1;
                }
                let enrolled_name = payload
                    .get("node")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&node_name)
                    .to_string();
                let enrollment = NodeEnrollment {
                    coordinator_url: cand.url.clone(),
                    node_name: enrolled_name.clone(),
                    agent_token: agent_token.clone(),
                    agent_host: host.to_string(),
                    agent_port: port,
                    advertise_url: Some(advertise),
                    discovery_method: Some(cand.method.as_str().to_string()),
                    joined_at: Some(chrono::Utc::now().to_rfc3339()),
                };
                if let Err(e) = save_node_enrollment(&enrollment) {
                    eprintln!("error saving enrollment state: {e}");
                    return 1;
                }
                println!(
                    "enrolled as {enrolled_name} via {} ({})",
                    cand.method, cand.url
                );
                println!("  state  ~/.cuttle/agent/node.json");
                println!("  slice  ~/.cuttle/agent/slice.json");

                announce_join_handshake(&payload).await;

                // Issue #56 remainder: warm this worker's OWN disk with the
                // models the coordinator expects it to serve. Best effort —
                // pulls warn on stderr and can never fail the join.
                let no_bootstrap = std::env::var("CUTTLE_NO_BOOTSTRAP")
                    .ok()
                    .is_some_and(|v| v.trim() == "1");
                for line in crate::model_get::warm_join_models(
                    &payload,
                    &crate::model_get::HubConfig::default(),
                    no_bootstrap,
                )
                .await
                {
                    eprintln!("{line}");
                }

                // The dial-back listener owns the agent port during pairing;
                // release it before the service starts.
                drop(dialback_guard);

                if no_service {
                    println!("agent service skipped (--no-service).");
                    println!("start it with:  cuttle agent service install");
                    return 0;
                }

                if let Err(e) = install_agent_service(None, None, None) {
                    eprintln!("enrollment saved, but the agent service failed: {e}");
                    eprintln!("run:  cuttle agent service install");
                    return 1;
                }

                let health_url = format!(
                    "http://127.0.0.1:{}/healthz",
                    enrollment.agent_port
                );
                let probe = reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_millis(500))
                    .build()
                    .ok();
                let mut live = false;
                if let Some(client) = probe {
                    for _ in 0..10 {
                        if client
                            .get(&health_url)
                            .send()
                            .await
                            .map(|r| r.status().is_success())
                            .unwrap_or(false)
                        {
                            live = true;
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
                if !live {
                    eprintln!(
                        "enrollment saved, but the agent is not answering on 127.0.0.1:{}",
                        enrollment.agent_port
                    );
                    eprintln!("check:  cuttle agent service status   (logs: ~/.cuttle/logs/)");
                    return 1;
                }

                println!("worker ready — agent service installed and running");
                println!("see the fleet from this machine:  cuttle top");
                return 0;
            }
            Ok((401, payload, _)) if candidates.len() > 1 => {
                // Another coordinator on the network didn't issue this code; try the next candidate.
                let detail = payload
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unauthorized");
                last_err = Some(format!("{} rejected code (401): {detail}", cand.url));
                continue;
            }
            Ok((code, payload, _)) => {
                let detail = payload
                    .get("error")
                    .and_then(|e| e.as_str())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| payload.to_string());
                eprintln!("join failed ({code}) at {}: {detail}", cand.url);
                return 1;
            }
            Err(e) => {
                last_err = Some(format!("{} unreachable: {e}", cand.url));
            }
        }
    }

    eprintln!(
        "join failed: {}",
        last_err.unwrap_or_else(|| "no candidate coordinator accepted the pairing code".into())
    );
    1
}
pub(crate) async fn cmd_node(cmd: NodeCmd) -> i32 {
    if let NodeCmd::Probe {
        name,
        cluster: explicit,
        json: json_out,
    } = cmd
    {
        let Some(c) = explicit.or_else(resolve_cluster_path) else {
            eprintln!("error: no cluster.yaml here and none recorded.");
            return 1;
        };
        let (_, controller_port, _) = cluster_ports(Some(&c));
        let res = match sync_enrolled_nodes_via_controller_or_local(
            &c,
            controller_port,
            name.as_deref(),
        )
        .await
        {
            Some(r) => r,
            None => match probe_enrolled_nodes(&c, name.as_deref()).await {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
        };
        if json_out {
            if let Ok(text) = serde_json::to_string_pretty(&res) {
                println!("{text}");
            }
            return 0;
        }
        if res.probed_nodes.is_empty() {
            println!("no enrolled agent nodes to probe");
            return 0;
        }
        println!("probed: {}", res.probed_nodes.join(", "));
        if res.added_backends.is_empty() {
            println!("new backends: none");
        } else {
            for b in &res.added_backends {
                println!(
                    "  + {}/{} -> {} ({} models)",
                    b.host,
                    b.backend,
                    b.control_url,
                    b.models.len()
                );
            }
        }
        if !res.unreachable_nodes.is_empty() {
            println!("unreachable: {}", res.unreachable_nodes.join(", "));
        }
        return 0;
    }

    let cluster = resolve_cluster_path();
    if cluster.is_none() && !matches!(cmd, NodeCmd::Add { .. }) {
        eprintln!("error: no cluster.yaml here and none recorded.");
        return 1;
    }

    match cmd {
        NodeCmd::Probe { .. } => unreachable!(),
        NodeCmd::Add {
            ttl,
            cluster: explicit_cluster,
            json: json_out,
        } => {
            let target_cluster = explicit_cluster.or(cluster);
            if target_cluster.is_none() {
                eprintln!("error: no cluster to enroll into — run `cuttle up --init` first.");
                return 1;
            }
            let (_, controller_port, _) = cluster_ports(target_cluster.as_deref());
            match issue_join_code(ttl) {
                Ok(cred) => {
                    let base = advertise_base();
                    let coordinator_url = format!("{base}:{controller_port}");
                    if json_out {
                        let out = json!({
                            "code": cred.code,
                            "token": cred.token,
                            "coordinator_url": coordinator_url,
                            "port": controller_port,
                            "expires_in": cred.ttl_seconds,
                        });
                        if let Ok(s) = serde_json::to_string_pretty(&out) {
                            println!("{s}");
                        }
                        return 0;
                    }
                    let mins = (cred.ttl_seconds.max(1) + 59) / 60;
                    println!("enroll the new machine with one command:");
                    println!();
                    println!("  cuttle join {}", cred.code);
                    println!();
                    println!("no cuttle on that machine yet? one line:");
                    println!(
                        "  curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh -s -- --code {}",
                        cred.code
                    );
                    println!();
                    println!(
                        "pairing code: {}  (single-use, expires in {} {})",
                        cred.code,
                        mins,
                        if mins == 1 { "minute" } else { "minutes" }
                    );
                    println!("the agent service installs automatically; then `cuttle top` shows the fleet.");
                    println!("if discovery cannot reach this host, pass the coordinator URL:");
                    println!(
                        "  cuttle join {} --coordinator {coordinator_url}",
                        cred.code
                    );
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        NodeCmd::Ls => {
            let c = cluster.unwrap();
            let site = match load_and_validate(&c) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            println!("cluster: {}", c.display());
            if let Some(hosts) = site.hosts_map() {
                for (k, v) in hosts {
                    let Some(name) = k.as_str() else { continue };
                    let os = v.get("os").and_then(|x| x.as_str()).unwrap_or("?");
                    let mem = v
                        .get("memory_gb")
                        .and_then(|x| x.as_f64())
                        .map(|m| {
                            if m.fract().abs() < 1e-9 {
                                format!("{}", m as i64)
                            } else {
                                format!("{m}")
                            }
                        })
                        .unwrap_or_else(|| "?".into());
                    let tag = v
                        .get("labels")
                        .and_then(|l| l.as_mapping())
                        .filter(|m| !m.is_empty())
                        .map(|m| {
                            let pairs: Vec<String> = m
                                .iter()
                                .filter_map(|(lk, lv)| {
                                    Some(format!("{}={}", lk.as_str()?, lv.as_str()?))
                                })
                                .collect();
                            format!(" · {}", pairs.join(", "))
                        })
                        .unwrap_or_default();
                    println!("  {name:<16} {os:<8} {mem} GB{tag}");
                }
            }
            0
        }
        NodeCmd::Remove { name } => {
            let c = cluster.unwrap();
            match remove_node(&c, &name) {
                Ok(()) => {
                    println!("removed {name} (agent token is void; the machine keeps its slice)");
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

#[test]
fn join_post_payload_match_is_silent() {
    let payload = json!({ "slice": {}, "cuttle_version": "0.8.22" });
    assert!(join_post_payload_lines(&payload, "0.8.22", false).is_empty());
}

#[test]
fn join_post_payload_no_coordinator_version_is_silent() {
    let payload = json!({ "slice": {} });
    assert!(join_post_payload_lines(&payload, "0.8.22", false).is_empty());
}

#[test]
fn join_post_payload_mismatch_names_both_versions() {
    let payload = json!({ "slice": {}, "cuttle_version": "0.9.0" });
    let lines = join_post_payload_lines(&payload, "0.8.22", false);
    let joined = lines.join("\n");
    assert!(joined.contains("0.8.22"), "local version missing: {joined}");
    assert!(joined.contains("0.9.0"), "coordinator version missing: {joined}");
}

#[test]
fn join_post_payload_worker_newer_warns_mismatch() {
    let payload = json!({ "slice": {}, "cuttle_version": "0.8.22" });
    let lines = join_post_payload_lines(&payload, "0.9.0", false);
    assert!(lines.iter().any(|l| l.contains("warning: version mismatch")));
    assert!(lines.iter().any(|l| l.contains("0.8.22") && l.contains("0.9.0")));
}

#[test]
fn join_post_payload_no_bootstrap_emits_skip_line() {
    let payload = json!({ "slice": {}, "cuttle_version": "0.9.0" });
    let lines = join_post_payload_lines(&payload, "0.8.22", true);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("bin bootstrap skipped:"));
    assert!(lines[0].contains("CUTTLE_NO_BOOTSTRAP=1"));
}
}
