//! Node/join/host family: pairing codes, worker enrollment, join handshake,
//! node listing/removal/probing, and `cuttle host add`.

use std::fs;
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
) -> anyhow::Result<ProbeSyncResult> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(6))
        .build()?;
    let url = format!("http://127.0.0.1:{controller_port}/nodes/probe");
    let mut request = crate::credentials::controller(client.post(url), Some(cluster));
    if let Some(node) = target_node {
        request = request.query(&[("node", node)]);
    }
    match request.send().await {
        Ok(resp) => {
            anyhow::ensure!(resp.status().is_success(), "controller rejected node probe ({})", resp.status());
            Ok(resp.json().await?)
        }
        // Only fall back when the controller could not be contacted. Never
        // repeat a mutation after an auth rejection or an ambiguous timeout.
        Err(err) if err.is_connect() && !err.is_timeout() => probe_enrolled_nodes(cluster, target_node).await,
        Err(err) => Err(err.into()),
    }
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
    let report = |result: anyhow::Result<()>| match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    };
    match cmd {
        NodeCmd::Plan { name, hardware, mac, ollama, cluster } => {
            return report(super::devices::remember(name, hardware, mac, ollama, cluster));
        }
        NodeCmd::Forget { name } => return report(super::devices::forget(name)),
        NodeCmd::Wake { name } => return report(super::devices::wake(&name)),
        _ => {}
    }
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
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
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
    if cluster.is_none() && matches!(cmd, NodeCmd::Ls) {
        return report(super::devices::print(None).await);
    }
    if cluster.is_none()
        && !matches!(
            cmd,
            NodeCmd::Add { .. } | NodeCmd::Install { .. } | NodeCmd::Purge { .. }
        )
    {
        eprintln!("error: no cluster.yaml here and none recorded.");
        return 1;
    }

    match cmd {
        NodeCmd::Probe { .. } | NodeCmd::Plan { .. } | NodeCmd::Forget { .. } | NodeCmd::Wake { .. } => unreachable!(),
        NodeCmd::Add {
            name,
            ttl,
            cluster: explicit_cluster,
            json: json_out,
        } => {
            let target_cluster = explicit_cluster.or(cluster);
            if name.as_deref().is_some_and(|n| !super::devices::valid_name(n)) {
                eprintln!("error: use a name like game-pc");
                return 1;
            }
            let suffix = name.as_deref().map(|n| format!(" --name {n}")).unwrap_or_default();
            if target_cluster.is_none() {
                eprintln!("error: no cluster to enroll into — run `cuttle up --init` first.");
                return 1;
            }
            if let (Some(name), Some(path)) = (name.as_deref(), target_cluster.as_deref()) {
                let site = match load_and_validate(path) {
                    Ok(site) => site,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                };
                if site.get("hosts").and_then(|h| h.get(name)).is_some_and(|h| h.get("agent_url").is_none()) {
                    eprintln!("error: {name} is already a configured host. Choose another worker name.");
                    return 1;
                }
            }
            let (_, controller_port, _) = cluster_ports(target_cluster.as_deref());
            match issue_join_code(ttl) {
                Ok(cred) => {
                    let base = advertise_base();
                    let coordinator_url = format!("{base}:{controller_port}");
                    if json_out {
                        let out = json!({
                            "name": name,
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
                    println!("  cuttle join {}{suffix}", cred.code);
                    println!();
                    println!("no cuttle on that machine yet? one line:");
                    println!(
                        "  curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh -s -- --code {}{suffix}",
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
                        "  cuttle join {}{suffix} --coordinator {coordinator_url}",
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
                    if v.get("agent_url").is_none() {
                        println!("  {name:<16} {os:<8} {mem} GB{tag}");
                    }
                }
            }
            report(super::devices::print(Some(&site)).await)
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
        NodeCmd::Install {
            host,
            coordinator,
            ttl,
            json: json_out,
        } => cmd_node_install(&host, coordinator.as_deref(), ttl, json_out),
        NodeCmd::Purge { host, keep_config } => cmd_node_purge(&host, keep_config, cluster),
    }
}

/// #104: the remote one-liner `node install` runs over SSH. The coordinator's
/// `/bootstrap.sh` installs a checksum-verified binary, then joins with `$1`
/// as the pairing code; the trailing `--` keeps the code from ever being
/// parsed as an sh option.
fn render_install_oneliner(coordinator_url: &str, code: &str) -> String {
    format!("curl -fsSL {coordinator_url}/bootstrap.sh | sh -s -- {code} --")
}

/// #104: remote uninstall script `node purge` pipes into `sh` over SSH.
/// Mirrors `crate::agent::uninstall_agent_service_with_ctl` in reverse: stop
/// the agent service (launchd plist on macOS, systemd user unit elsewhere),
/// remove the installed binary, and unless `keep_config` remove the
/// `~/.cuttle/agent` state. Never touches `~/.cuttle/models` or any cluster
/// file. Exits non-zero when the agent service exists but fails to stop, so
/// `node purge` reports the failure instead of pretending success.
fn render_purge_script(keep_config: bool) -> String {
    let config_step = if keep_config {
        "echo \"[purge] keeping $STATE (enrollment state preserved)\""
    } else {
        "if [ -d \"$STATE\" ]; then rm -rf \"$STATE\"; echo \"[purge] removed $STATE\"; fi"
    };
    format!(
        r#"#!/bin/sh
set -eu
# cuttle node --purge remote script (#104). Stops the cuttle-agent service,
# removes the installed binary and (unless --keep-config) ~/.cuttle/agent.
# Never touches model caches or cluster files.
STATE="$HOME/.cuttle/agent"
BIN="$HOME/.local/bin/cuttle"
fail=0

stop_darwin() {{
    PLIST="$HOME/Library/LaunchAgents/com.cuttle.agent.plist"
    [ -f "$PLIST" ] || {{ echo "[purge] no cuttle-agent service installed"; return 0; }}
    UID_NUM=$(id -u)
    if ! launchctl bootout "gui/$UID_NUM" "$PLIST" 2>/dev/null; then
        # bootout fails when the job is not currently loaded; only a failure
        # with the job still loaded is a real stop failure.
        if launchctl print "gui/$UID_NUM/com.cuttle.agent" >/dev/null 2>&1; then
            echo "[purge] error: could not stop com.cuttle.agent" >&2
            fail=1
        fi
    fi
    rm -f "$PLIST"
    echo "[purge] cuttle-agent service removed"
}}

stop_linux() {{
    UNIT="$HOME/.config/systemd/user/cuttle-agent.service"
    [ -f "$UNIT" ] || {{ echo "[purge] no cuttle-agent service installed"; return 0; }}
    if ! systemctl --user disable --now cuttle-agent.service; then
        echo "[purge] error: could not stop cuttle-agent.service" >&2
        fail=1
    fi
    rm -f "$UNIT"
    systemctl --user daemon-reload >/dev/null 2>&1 || true
    echo "[purge] cuttle-agent service removed"
}}

echo "[purge] stopping agent service"
OS=$(uname -s)
case "$OS" in
    Darwin) stop_darwin ;;
    Linux) stop_linux ;;
    *) echo "[purge] unsupported platform $OS; skipping service stop" >&2; fail=1 ;;
esac

if [ -x "$BIN" ]; then
    rm -f "$BIN"
    echo "[purge] removed $BIN"
else
    echo "[purge] no binary at $BIN"
fi

{config_step}

[ "$fail" -eq 0 ] || exit 1
echo "[purge] done"
"#
    )
}

/// #104: SSH remote exec (BatchMode, non-interactive). `stdin` is piped to
/// the remote shell when given. Returns stderr on failure so callers can
/// surface the remote cause.
fn ssh_run(host: &str, remote_command: &str, stdin: Option<&str>) -> Result<(), String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=accept-new",
            host,
            remote_command,
        ])
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh spawn failed: {e}"))?;
    if let Some(text) = stdin {
        child
            .stdin
            .as_mut()
            .ok_or_else(|| "ssh stdin unavailable".to_string())?
            .write_all(text.as_bytes())
            .map_err(|e| format!("ssh stdin write failed: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("ssh wait failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        return Err(format!("ssh exit {code}: {}", stderr.trim()));
    }
    Ok(())
}

/// `cuttle node install <host>`: issue a pairing code, then run the
/// coordinator's /bootstrap.sh one-liner on the target over SSH.
fn cmd_node_install(host: &str, coordinator: Option<&str>, ttl: i64, json_out: bool) -> i32 {
    let coordinator_url = match coordinator {
        Some(url) => url.trim_end_matches('/').to_string(),
        None => {
            let Some(c) = resolve_cluster_path() else {
                eprintln!("error: no cluster.yaml here and none recorded — pass --coordinator <url>.");
                return 1;
            };
            let (_, controller_port, _) = cluster_ports(Some(&c));
            format!("{}:{controller_port}", advertise_base())
        }
    };

    let cred = match issue_join_code(ttl) {
        Ok(cred) => cred,
        Err(e) => {
            eprintln!("error: failed to issue pairing code: {e}");
            return 1;
        }
    };

    if json_out {
        let out = json!({
            "host": host,
            "code": cred.code,
            "coordinator_url": coordinator_url,
            "expires_in": cred.ttl_seconds,
        });
        match serde_json::to_string_pretty(&out) {
            Ok(s) => {
                println!("{s}");
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        }
    } else {
        let mins = (cred.ttl_seconds.max(1) + 59) / 60;
        println!("pairing code: {} (valid ~{mins} minute{})", cred.code, if mins == 1 { "" } else { "s" });
        println!("coordinator: {coordinator_url}");
        println!("installing on {host} via ssh (BatchMode, non-interactive)...");
        let oneliner = render_install_oneliner(&coordinator_url, &cred.code);
        if let Err(e) = ssh_run(host, &oneliner, None) {
            eprintln!("error: remote bootstrap failed on {host}: {e}");
            eprintln!("the pairing code {0} stays valid — retry with `cuttle node install {host} --coordinator {1}`", cred.code, coordinator_url);
            return 1;
        }
        println!("worker bootstrap finished on {host} (check `cuttle node ls` for enrollment).");
        0
    }
}

/// `cuttle node purge <host>`: uninstall the remote agent over SSH, then
/// un-enroll the host from cluster.yaml locally. The remote script never
/// touches ~/.cuttle/models; the local un-enrollment reuses `remove_node`
/// (which refuses while model placements still reference the host).
fn cmd_node_purge(host: &str, keep_config: bool, cluster: Option<PathBuf>) -> i32 {
    println!("purging cuttle worker on {host} via ssh (BatchMode, non-interactive)...");
    let script = render_purge_script(keep_config);
    if let Err(e) = ssh_run(host, "sh -s", Some(&script)) {
        eprintln!("error: remote purge failed on {host}: {e}");
        return 1;
    }
    println!("remote agent removed from {host}.");

    let Some(c) = cluster else {
        println!("no cluster.yaml here and none recorded — skipping local un-enrollment.");
        return 0;
    };
    match find_node_for_host(&c, host) {
        Some(name) => match remove_node(&c, &name) {
            Ok(()) => {
                println!("un-enrolled {name} from cluster.yaml (agent token is void)");
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        },
        None => {
            println!("{host} is not an enrolled node in cluster.yaml — nothing to un-enroll.");
            0
        }
    }
}

/// #104: map an ssh target (`user@host`, ssh alias, or bare hostname) to the
/// cluster node name it refers to. Exact name match wins; otherwise the host
/// part of a `user@host` target is matched against node names.
fn find_node_for_host(cluster_path: &Path, host: &str) -> Option<String> {
    let raw = fs::read_to_string(cluster_path).ok()?;
    let value: serde_yaml_ng::Value = serde_yaml_ng::from_str(&raw).ok()?;
    let names: Vec<String> = value
        .as_mapping()?
        .get(serde_yaml_ng::Value::from("hosts"))
        .and_then(|h| h.as_mapping())
        .map(|table| {
            table
                .keys()
                .filter_map(|k| k.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(name) = names.iter().find(|n| n.as_str() == host) {
        return Some(name.clone());
    }
    let host_part = host.rsplit('@').next().unwrap_or(host);
    names.into_iter().find(|n| n == host_part)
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

#[test]
fn install_oneliner_pins_coordinator_code_and_trailing_dash() {
    let line = render_install_oneliner("http://10.0.0.30:8099", "abcd-1234");
    assert_eq!(
        line,
        "curl -fsSL http://10.0.0.30:8099/bootstrap.sh | sh -s -- abcd-1234 --"
    );
}

#[test]
fn install_oneliner_trims_nothing_but_embeds_url_verbatim() {
    // Trailing-slash trimming is the caller's job (cmd_node_install);
    // the generator must not mangle the URL it is given.
    let line = render_install_oneliner("https://cuttle.example.com/", "CODE");
    assert!(line.contains("https://cuttle.example.com//bootstrap.sh"), "{line}");
    assert!(line.ends_with("sh -s -- CODE --"), "{line}");
}

#[test]
fn purge_script_stops_service_removes_binary_and_state_by_default() {
    let script = render_purge_script(false);
    assert!(script.starts_with("#!/bin/sh"), "{script}");
    assert!(script.contains("set -eu"), "{script}");
    // macOS launchd mirror of install_agent_service_with_ctl
    assert!(script.contains("com.cuttle.agent"), "{script}");
    assert!(script.contains("launchctl bootout"), "{script}");
    assert!(
        script.contains("$HOME/Library/LaunchAgents/com.cuttle.agent.plist"),
        "{script}"
    );
    // Linux systemd mirror
    assert!(script.contains("cuttle-agent.service"), "{script}");
    assert!(script.contains("systemctl --user disable --now"), "{script}");
    // binary + agent state removal
    assert!(script.contains("$HOME/.local/bin/cuttle"), "{script}");
    assert!(script.contains("rm -rf \"$STATE\""), "{script}");
    assert!(script.contains("STATE=\"$HOME/.cuttle/agent\""), "{script}");
    // never touches models or cluster files
    assert!(!script.contains(".cuttle/models"), "{script}");
    assert!(!script.contains("cluster.yaml"), "{script}");
    // a failed service stop must fail the script
    assert!(script.contains("fail=1"), "{script}");
    assert!(script.contains("exit 1"), "{script}");
}

#[test]
fn purge_script_keep_config_preserves_agent_state() {
    let script = render_purge_script(true);
    assert!(script.contains("keeping $STATE"), "{script}");
    assert!(!script.contains("rm -rf \"$STATE\""), "{script}");
    // binary removal still happens even with --keep-config
    assert!(script.contains("rm -f \"$BIN\""), "{script}");
}

#[test]
fn purge_script_is_valid_shell_syntax() {
    // Same posture as the /bootstrap.sh test in rs_controller.rs: the
    // rendered script must parse before it is ever piped to a remote sh.
    for keep_config in [false, true] {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("purge.sh");
        std::fs::write(&path, render_purge_script(keep_config)).unwrap();
        let out = std::process::Command::new("sh")
            .arg("-n")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "sh -n failed (keep_config={keep_config}): {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
}
