use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::agent::NodeEnrollment;
use crate::controller::runtime::{Controller, ControllerConfig};
use crate::daemon::{ChildStatus, Daemon};
use crate::render::{host_is_local, gateway_local_only, render_controller};
use crate::schema::{load_site, Site};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostSummary {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online: Option<bool>,
    /// `"up"` | `"degraded"` | `"down"`, taken from the controller payload's
    /// node health; absent on older controller payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// Epoch seconds of the up→down transition; only present with health
    /// `"down"` (payload field `down_since`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_down_since: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backends: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusSource {
    /// `"local"` on the coordinator, `"remote"` on an enrolled worker or remote client.
    pub mode: String,
    /// Node name of the coordinator that produced the snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<String>,
    /// Coordinator base URL (set for remote queries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_url: Option<String>,
    /// Worker node name from which `cuttle status` was queried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queried_from: Option<String>,
    /// Transport used for remote queries: `"agent"` or `"direct"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DecisioningStatus {
    /// Configured classifier model; empty when no decisioning block exists.
    pub model: String,
    /// `"structured"` when the router runs the classifier, `"heuristic"` when
    /// unset or degraded — an off-box classifier under local-only is rejected
    /// by the router, matching the doctor "local-only decisioning" row.
    pub method: String,
    /// Runtime health requires a live router probe at :4000, which status does
    /// not collect; null until a follow-up wires it.
    pub healthy: Option<bool>,
}

impl Default for DecisioningStatus {
    fn default() -> Self {
        Self {
            model: String::new(),
            method: "heuristic".to_string(),
            healthy: None,
        }
    }
}

/// Site-config policy state for the status JSON (#93): local-only detection
/// reuses `render::gateway_local_only` — the same definition the render and
/// doctor paths use — so status never carries its own second definition.
fn policy_from_site(site: &Site) -> (bool, DecisioningStatus) {
    let local_only = gateway_local_only(site);
    let dec_field = |key: &str| {
        site.get("decisioning")
            .and_then(|d| d.get(serde_yaml_ng::Value::from(key)))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let model = dec_field("model");
    let base_url = dec_field("base_url");
    // Unset decisioning, or a public-cloud classifier under local-only, both
    // end up on the router's heuristic path.
    let method = if dec_field("method")=="heuristic" || model.is_empty()
        || base_url.is_empty()
        || (local_only && !host_is_local(&base_url))
    {
        "heuristic"
    } else if dec_field("method") == "decisions" {
        "decisions"
    } else {
        "structured"
    };
    (
        local_only,
        DecisioningStatus {
            model,
            method: method.to_string(),
            healthy: None,
        },
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub cluster: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<String>,
    #[serde(default)]
    pub children: BTreeMap<String, ChildStatus>,
    #[serde(default)]
    pub hosts: Vec<HostSummary>,
    #[serde(default)]
    pub controller: Option<Value>,
    /// Local-only mode as declared in the coordinator's site config (#93).
    #[serde(default)]
    pub local_only: bool,
    /// Decisioning model/method as declared in the coordinator's site config (#93).
    #[serde(default)]
    pub decisioning: DecisioningStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<StatusSource>,
    /// Issue #89: deployments whose concurrency slots litellm reports fully
    /// held while the router tracks zero in-flight streams for them — the
    /// wedged list from the local router's `/telemetry`. Empty when nothing
    /// is wedged, when the router is unreachable, or on remote snapshots from
    /// a coordinator that does not populate it.
    #[serde(default)]
    pub wedged: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteStatusError {
    pub coordinator_url: String,
    pub queried_from: Option<String>,
    pub detail: String,
}

impl fmt::Display for RemoteStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "error: coordinator unreachable at {} ({})",
            self.coordinator_url, self.detail
        )?;
        if let Some(node) = self.queried_from.as_deref().filter(|s| !s.is_empty()) {
            writeln!(f, "node: {node}")?;
        }
        write!(
            f,
            "hint: check that the coordinator is running (`cuttle up` on the coordinator) and run `cuttle netcheck` to diagnose connectivity"
        )
    }
}

impl std::error::Error for RemoteStatusError {}

pub fn short_hostname() -> String {
    sysinfo::System::host_name()
        .and_then(|h| {
            let trimmed = h.trim();
            let short = trimmed.split('.').next().unwrap_or(trimmed).trim();
            (!short.is_empty()).then(|| short.to_string())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

pub fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

pub fn coordinator_name_from_hosts(hosts: &Map<String, Value>) -> String {
    let local_hosts: Vec<&str> = hosts
        .iter()
        .filter_map(|(name, val)| {
            let is_local = val
                .get("is_local")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            is_local.then_some(name.as_str())
        })
        .collect();
    if local_hosts.len() == 1 {
        return local_hosts[0].to_string();
    }
    if local_hosts.len() > 1 {
        let self_host = short_hostname().to_ascii_lowercase();
        if let Some(matched) = local_hosts
            .iter()
            .find(|h| h.eq_ignore_ascii_case(&self_host))
        {
            return (*matched).to_string();
        }
        return local_hosts[0].to_string();
    }
    short_hostname()
}

pub fn coordinator_name_from_config(cfg: &ControllerConfig) -> String {
    coordinator_name_from_hosts(&cfg.hosts)
}

pub fn hosts_from_state(
    site_hosts: Option<&Map<String, Value>>,
    ctl_state: Option<&Value>,
) -> Vec<HostSummary> {
    #[derive(Default)]
    struct Acc {
        os: Option<String>,
        chip: Option<String>,
        memory_gb: Option<f64>,
        online: Option<bool>,
        health: Option<String>,
        health_down_since: Option<f64>,
        backends: BTreeSet<String>,
    }

    let mut by_name: BTreeMap<String, Acc> = BTreeMap::new();

    if let Some(hosts) = site_hosts {
        for (name, hval) in hosts {
            let acc = by_name.entry(name.clone()).or_default();
            if let Some(os) = hval.get("os").and_then(|v| v.as_str()) {
                acc.os = Some(os.to_string());
            }
            if let Some(chip) = hval
                .get("chip")
                .or_else(|| hval.get("gpu"))
                .and_then(|v| v.as_str())
            {
                acc.chip = Some(chip.to_string());
            }
            if let Some(mem) = hval.get("memory_gb").and_then(|v| v.as_f64()) {
                acc.memory_gb = Some(mem);
            }
            if let Some(bmap) = hval.get("backends").and_then(|v| v.as_object()) {
                for bname in bmap.keys() {
                    acc.backends.insert(bname.clone());
                }
            }
        }
    }

    if let Some(ctl) = ctl_state {
        if let Some(nodes) = ctl.get("nodes").and_then(|v| v.as_object()) {
            for (name, nval) in nodes {
                let acc = by_name.entry(name.clone()).or_default();
                if acc.os.is_none() {
                    if let Some(os) = nval
                        .get("os")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        acc.os = Some(os.to_string());
                    }
                }
                if acc.chip.is_none() {
                    if let Some(chip) = nval
                        .get("chip")
                        .or_else(|| nval.get("gpu_name"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        acc.chip = Some(chip.to_string());
                    }
                }
                if acc.memory_gb.is_none() {
                    if let Some(mem) = nval.get("mem_total_gb").and_then(|v| v.as_f64()) {
                        acc.memory_gb = Some(mem);
                    }
                }
                if let Some(online) = nval.get("online").and_then(|v| v.as_bool()) {
                    acc.online = Some(online);
                }
                if let Some(health) = nval.get("health").and_then(|v| v.as_str()) {
                    acc.health = Some(health.to_string());
                }
                if let Some(ds) = nval.get("down_since").and_then(|v| v.as_f64()) {
                    acc.health_down_since = Some(ds);
                }
            }
        }

        if let Some(backends) = ctl.get("backends").and_then(|v| v.as_object()) {
            for (key, bval) in backends {
                let host = bval
                    .get("host")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| key.split_once('/').map(|(h, _)| h));
                let backend = bval
                    .get("backend")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| key.split_once('/').map(|(_, b)| b));
                if let Some(h) = host {
                    let acc = by_name.entry(h.to_string()).or_default();
                    if let Some(b) = backend {
                        acc.backends.insert(b.to_string());
                    }
                }
            }
        }
    }

    by_name
        .into_iter()
        .map(|(name, acc)| HostSummary {
            name,
            os: acc.os,
            chip: acc.chip,
            memory_gb: acc.memory_gb,
            online: acc.online,
            health: acc.health,
            health_down_since: acc.health_down_since,
            backends: acc.backends.into_iter().collect(),
        })
        .collect()
}

pub fn build_local_status(cluster: &Path, ctl_state: Option<Value>) -> StatusSnapshot {
    let daemon = Daemon::new(cluster, None, "rendered");
    let state = daemon.status();
    let children: BTreeMap<String, ChildStatus> = state.children.into_iter().collect();

    let site = load_site(cluster).ok();
    let (cluster_name, site_hosts, policy) = match &site {
        Some(site) => {
            let cname = site
                .raw
                .get("name")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            let hosts = render_controller(site)
                .ok()
                .and_then(|v| v.get("hosts").and_then(|h| h.as_object()).cloned());
            let policy = policy_from_site(site);
            (cname, hosts, policy)
        }
        None => (None, None, (false, DecisioningStatus::default())),
    };

    let wedged = fetch_wedged_blocking(
        site.as_ref()
            .map(gateway_port_from_site)
            .unwrap_or(DEFAULT_GATEWAY_PORT),
    )
    .unwrap_or_default();

    let coordinator = site_hosts
        .as_ref()
        .map(coordinator_name_from_hosts)
        .unwrap_or_else(short_hostname);
    let hosts = hosts_from_state(site_hosts.as_ref(), ctl_state.as_ref());

    StatusSnapshot {
        cluster: state.cluster,
        cluster_name,
        coordinator: Some(coordinator.clone()),
        children,
        hosts,
        controller: ctl_state,
        local_only: policy.0,
        decisioning: policy.1,
        wedged,
        source: Some(StatusSource {
            mode: "local".to_string(),
            coordinator: Some(coordinator),
            coordinator_url: None,
            queried_from: None,
            via: None,
        }),
    }
}

pub async fn build_controller_status(
    controller: &Controller,
    site_path: Option<&Path>,
) -> StatusSnapshot {
    let ctl_state = controller.state().await;
    let cfg = controller.config_snapshot().await;
    let site = site_path.and_then(|p| load_site(p).ok());
    let (local_only, decisioning) = site
        .as_ref()
        .map(policy_from_site)
        .unwrap_or((false, DecisioningStatus::default()));

    let cluster_name = cfg
        .raw
        .get("cluster_name")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or_else(|| {
            site.as_ref().and_then(|s| {
                s.raw.get("name").and_then(|v| v.as_str()).map(ToString::to_string)
            })
        });

    let (cluster, children) = match site_path {
        Some(p) => {
            let owned = p.to_path_buf();
            let status = tokio::task::spawn_blocking(move || {
                Daemon::new(&owned, None, "rendered").status()
            })
            .await
            .ok();
            match status {
                Some(st) => (st.cluster, st.children.into_iter().collect()),
                None => (p.to_string_lossy().into_owned(), BTreeMap::new()),
            }
        }
        None => (
            cluster_name.clone().unwrap_or_else(|| "cluster".to_string()),
            BTreeMap::new(),
        ),
    };

    let coordinator = coordinator_name_from_config(&cfg);
    let hosts = hosts_from_state(Some(&cfg.hosts), Some(&ctl_state));

    // Issue #89: the coordinator's own router reports wedged deployments;
    // surface them here so remote `cuttle status` sees the same list.
    let wedged_port = site
        .as_ref()
        .map(gateway_port_from_site)
        .unwrap_or_else(|| {
            cfg.raw
                .get("gateway")
                .and_then(|g| g.get("port"))
                .and_then(|v| v.as_u64())
                .unwrap_or(DEFAULT_GATEWAY_PORT as u64) as u16
        });
    let wedged = match reqwest::Client::builder().no_proxy().build() {
        Ok(client) => fetch_wedged_deployments(&client, wedged_port).await.unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    StatusSnapshot {
        cluster,
        cluster_name,
        coordinator: Some(coordinator),
        children,
        hosts,
        controller: Some(ctl_state),
        local_only,
        decisioning,
        wedged,
        source: None,
    }
}

pub async fn fetch_coordinator_status(
    client: &reqwest::Client,
    coordinator_url: &str,
    queried_from: &str,
    via: &str,
) -> Result<StatusSnapshot, RemoteStatusError> {
    let base = normalize_url(coordinator_url);
    let q_from = if queried_from.trim().is_empty() {
        short_hostname()
    } else {
        queried_from.trim().to_string()
    };

    let status_url = format!("{base}/status");
    let resp = client.get(&status_url).send().await.map_err(|e| RemoteStatusError {
        coordinator_url: base.clone(),
        queried_from: Some(q_from.clone()),
        detail: e.to_string(),
    })?;

    if resp.status().is_success() {
        let mut snap = resp
            .json::<StatusSnapshot>()
            .await
            .map_err(|e| RemoteStatusError {
                coordinator_url: base.clone(),
                queried_from: Some(q_from.clone()),
                detail: format!("invalid status payload from coordinator: {e}"),
            })?;
        if snap.hosts.is_empty() {
            snap.hosts = hosts_from_state(None, snap.controller.as_ref());
        }
        snap.source = Some(StatusSource {
            mode: "remote".to_string(),
            coordinator: snap.coordinator.clone(),
            coordinator_url: Some(base),
            queried_from: Some(q_from),
            via: Some(via.to_string()),
        });
        return Ok(snap);
    }

    // Backwards compatibility with older coordinators that only expose `/state`.
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        let state_url = format!("{base}/state");
        let state_resp =
            client
                .get(&state_url)
                .send()
                .await
                .map_err(|e| RemoteStatusError {
                    coordinator_url: base.clone(),
                    queried_from: Some(q_from.clone()),
                    detail: e.to_string(),
                })?;
        if !state_resp.status().is_success() {
            return Err(RemoteStatusError {
                coordinator_url: base,
                queried_from: Some(q_from),
                detail: format!("HTTP {}", state_resp.status().as_u16()),
            });
        }
        let ctl_state = state_resp
            .json::<Value>()
            .await
            .map_err(|e| RemoteStatusError {
                coordinator_url: base.clone(),
                queried_from: Some(q_from.clone()),
                detail: format!("invalid state payload from coordinator: {e}"),
            })?;
        let hosts = hosts_from_state(None, Some(&ctl_state));
        return Ok(StatusSnapshot {
            cluster: base.clone(),
            cluster_name: None,
            coordinator: None,
            children: BTreeMap::new(),
            hosts,
            controller: Some(ctl_state),
            local_only: false,
            decisioning: DecisioningStatus::default(),
            wedged: Vec::new(),
            source: Some(StatusSource {
                mode: "remote".to_string(),
                coordinator: None,
                coordinator_url: Some(base),
                queried_from: Some(q_from),
                via: Some(via.to_string()),
            }),
        });
    }

    Err(RemoteStatusError {
        coordinator_url: base,
        queried_from: Some(q_from),
        detail: format!("HTTP {}", resp.status().as_u16()),
    })
}

pub async fn fetch_worker_status(
    enrollment: &NodeEnrollment,
) -> Result<StatusSnapshot, RemoteStatusError> {
    let base = normalize_url(&enrollment.coordinator_url);
    let q_from = if enrollment.node_name.trim().is_empty() {
        short_hostname()
    } else {
        enrollment.node_name.trim().to_string()
    };

    // First try the local node agent proxy if we have a token and port.
    if !enrollment.agent_token.is_empty() && enrollment.agent_port > 0 {
        if let Ok(agent_client) = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(15))
            .build()
        {
            let agent_url = format!("http://127.0.0.1:{}/status", enrollment.agent_port);
            if let Ok(resp) = agent_client
                .get(&agent_url)
                .header("X-Cuttle-Token", &enrollment.agent_token)
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(mut snap) = resp.json::<StatusSnapshot>().await {
                        let matches_coord = snap
                            .source
                            .as_ref()
                            .and_then(|s| s.coordinator_url.as_deref())
                            .map(|u| normalize_url(u) == base)
                            .unwrap_or(false);
                        if matches_coord {
                            if let Some(src) = snap.source.as_mut() {
                                src.via = Some("agent".to_string());
                                if src.queried_from.is_none() {
                                    src.queried_from = Some(q_from.clone());
                                }
                            }
                            return Ok(snap);
                        }
                    }
                } else if matches!(
                    resp.status(),
                    reqwest::StatusCode::BAD_GATEWAY | reqwest::StatusCode::SERVICE_UNAVAILABLE
                ) {
                    if let Ok(body) = resp.json::<Value>().await {
                        let matches_coord = body
                            .get("coordinator_url")
                            .and_then(|v| v.as_str())
                            .map(|u| normalize_url(u) == base)
                            .unwrap_or(false);
                        if matches_coord {
                            let detail = body
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("agent could not reach coordinator")
                                .to_string();
                            return Err(RemoteStatusError {
                                coordinator_url: base,
                                queried_from: Some(q_from),
                                detail,
                            });
                        }
                    }
                }
            }
        }
    }

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| RemoteStatusError {
            coordinator_url: base.clone(),
            queried_from: Some(q_from.clone()),
            detail: e.to_string(),
        })?;
    fetch_coordinator_status(&client, &base, &q_from, "direct").await
}

/// Gateway port default shared with the doctor probes (`gateway.port`).
const DEFAULT_GATEWAY_PORT: u16 = 4000;

/// Gateway port from the site config, derived the same way the doctor
/// `gateway :port` probe does.
fn gateway_port_from_site(site: &Site) -> u16 {
    site.gateway_map()
        .and_then(|g| g.get(serde_yaml_ng::Value::from("port")))
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
        .unwrap_or(DEFAULT_GATEWAY_PORT as u64) as u16
}

/// Deployment names from a router `/telemetry` payload. An absent `wedged`
/// field means an older router with nothing wedged — not an error (#89).
fn wedged_from_telemetry(json: &Value) -> Vec<String> {
    json.get("wedged")
        .and_then(|v| v.as_array())
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e.get("deployment").and_then(|v| v.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Issue #89: best-effort fetch of the router's `/telemetry` wedged list.
/// `None` covers unreachable, non-success, or non-JSON — the caller then
/// emits no wedged output at all: not a false all-clear (the doctor
/// `gateway :port` row already reports the outage) and not a false alarm,
/// matching the served-context rows' unreachable semantics. A reachable
/// router with no `wedged` field yields `Some(vec![])`.
pub(crate) async fn fetch_wedged_deployments(
    client: &reqwest::Client,
    port: u16,
) -> Option<Vec<String>> {
    let url = format!("http://127.0.0.1:{port}/telemetry");
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json: Value = resp.json().await.ok()?;
    Some(wedged_from_telemetry(&json))
}

/// Sync wrapper for `build_local_status`: the status CLI may already be
/// inside a tokio runtime, and reqwest futures need one, so the probe runs
/// on its own thread with a single-thread runtime. The 2-second request
/// timeout bounds how long the join can wait.
fn fetch_wedged_blocking(port: u16) -> Option<Vec<String>> {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
        else {
            return None;
        };
        let Ok(client) = reqwest::Client::builder().no_proxy().build() else {
            return None;
        };
        rt.block_on(fetch_wedged_deployments(&client, port))
    })
    .join()
    .unwrap_or(None)
}

fn format_gb(gb: f64) -> String {
    if (gb.fract()).abs() < 0.05 {
        format!("{} GB", gb.round() as i64)
    } else {
        format!("{gb:.1} GB")
    }
}

/// Compact age for the human host line: `42s`, `5m`, `3h`.
fn format_age(secs: f64) -> String {
    if secs < 90.0 {
        format!("{}s", secs.round() as i64)
    } else if secs < 5400.0 {
        format!("{}m", (secs / 60.0).round() as i64)
    } else {
        format!("{}h", (secs / 3600.0).round() as i64)
    }
}

pub fn render_status_human(snapshot: &StatusSnapshot) -> String {
    let mut lines = Vec::new();
    lines.push(format!("cluster: {}", snapshot.cluster));

    if let Some(src) = &snapshot.source {
        if src.mode == "remote" {
            let url = src.coordinator_url.as_deref().unwrap_or("");
            let coord_label = match (src.coordinator.as_deref().filter(|s| !s.is_empty()), url) {
                (Some(c), u) if !u.is_empty() => format!("{c} ({u})"),
                (Some(c), _) => c.to_string(),
                (None, u) => u.to_string(),
            };
            let queried = src
                .queried_from
                .as_deref()
                .filter(|s| !s.is_empty());
            match queried {
                Some(q) => lines.push(format!(
                    "source: coordinator {coord_label} — queried from {q}"
                )),
                None => lines.push(format!("source: coordinator {coord_label}")),
            }
        }
    }

    for (name, info) in &snapshot.children {
        let mark = if info.alive && info.healthy {
            "up"
        } else if info.alive {
            "starting"
        } else {
            "down"
        };
        let pid = info
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        let untracked = info
            .untracked_pid
            .map(|p| format!("  untracked pid {p}"))
            .unwrap_or_default();
        let stale = if info.stale_binary {
            "  stale binary (run: cuttle apply)"
        } else {
            ""
        };
        lines.push(format!(
            "  {:<18} {:<9} pid {}  port {}{untracked}{stale}",
            name, mark, pid, info.port
        ));
    }

    if !snapshot.hosts.is_empty() {
        lines.push(format!("  hosts: {}", snapshot.hosts.len()));
        for h in &snapshot.hosts {
            let os = h.os.as_deref().unwrap_or("-");
            let mem = h
                .memory_gb
                .map(format_gb)
                .unwrap_or_else(|| "-".to_string());
            let state = match (h.health.as_deref(), h.online) {
                (Some("down"), _) => match h.health_down_since {
                    Some(ts) => {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs_f64())
                            .unwrap_or(ts);
                        format!("down (since {} ago)", format_age((now - ts).max(0.0)))
                    }
                    None => "down".to_string(),
                },
                (Some(health), _) => health.to_string(),
                (None, Some(true)) => "online".to_string(),
                (None, Some(false)) => "offline".to_string(),
                (None, None) => "-".to_string(),
            };
            let backends = if h.backends.is_empty() {
                "-".to_string()
            } else {
                h.backends.join(", ")
            };
            lines.push(format!(
                "    {:<16} {:<7} {:<8} {:<8} backends: {}",
                h.name, os, mem, state, backends
            ));
        }
    }

    match &snapshot.controller {
        Some(ctl) => {
            let backends = ctl.get("backends").and_then(|v| v.as_object());
            let bcount = backends.map(|m| m.len()).unwrap_or(0);
            let loaded: usize = backends
                .map(|m| {
                    m.values()
                        .filter_map(|b| b.get("models").and_then(|x| x.as_array()).map(|a| a.len()))
                        .sum()
                })
                .unwrap_or(0);
            lines.push(format!(
                "  backends reporting: {bcount}, models loaded: {loaded}"
            ));
            if let Some(bmap) = backends {
                let mut bkeys: Vec<&String> = bmap.keys().collect();
                bkeys.sort();
                for k in bkeys {
                    let b = &bmap[k];
                    let err = b
                        .get("error")
                        .filter(|v| !v.is_null())
                        .and_then(|v| v.as_str());
                    if let Some(e) = err {
                        let sup = b
                            .get("capabilities")
                            .and_then(|c| c.get("supervise"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if e.contains("refused") || e.contains("unreachable") {
                            let note = if sup {
                                "supervised, starts on demand"
                            } else {
                                "not running"
                            };
                            lines.push(format!("    {k}: {note}"));
                        } else {
                            lines.push(format!("    {k}: unreachable ({e})"));
                        }
                        if let Some(hint) = b.get("hint").and_then(|v| v.as_str()) {
                            lines.push(format!("      hint: {hint}"));
                        }
                    } else {
                        let n = b
                            .get("models")
                            .and_then(|v| v.as_array())
                            .map(|a| a.len())
                            .unwrap_or(0);
                        lines.push(format!("    {k}: {n} loaded"));
                    }
                }
            }
        }
        None => {
            lines.push(
                "  controller state unavailable (is the stack up? run `cuttle up`)".to_string(),
            );
        }
    }

    // Issue #89: a wedged deployment is the "one machine silently stops being
    // used" failure — surface it instead of reporting green.
    for deployment in &snapshot.wedged {
        lines.push(format!(
            "  wedged: {deployment} — slots stuck, 0 in flight"
        ));
    }

    lines.join("\n")
}

pub fn render_status_json(snapshot: &StatusSnapshot) -> Value {
    let mut children = Map::new();
    for (name, info) in &snapshot.children {
        children.insert(
            name.clone(),
            json!({
                "alive": info.alive,
                "healthy": info.healthy,
                "pid": info.pid,
                "port": info.port,
            }),
        );
    }

    let mut out = Map::new();
    out.insert("cluster".into(), json!(snapshot.cluster));
    if let Some(cname) = &snapshot.cluster_name {
        out.insert("cluster_name".into(), json!(cname));
    }
    if let Some(coord) = &snapshot.coordinator {
        out.insert("coordinator".into(), json!(coord));
    }
    if let Some(src) = &snapshot.source {
        out.insert(
            "source".into(),
            serde_json::to_value(src).unwrap_or(Value::Null),
        );
    }
    out.insert("children".into(), Value::Object(children));
    out.insert(
        "hosts".into(),
        serde_json::to_value(&snapshot.hosts).unwrap_or_else(|_| json!([])),
    );
    out.insert(
        "controller".into(),
        snapshot.controller.clone().unwrap_or(Value::Null),
    );
    out.insert("local_only".into(), json!(snapshot.local_only));
    out.insert(
        "decisioning".into(),
        serde_json::to_value(&snapshot.decisioning).unwrap_or(Value::Null),
    );
    out.insert("wedged".into(), json!(snapshot.wedged));
    Value::Object(out)
}

#[cfg(test)]
mod wedged_tests {
    use super::*;

    fn snapshot_with_wedged(wedged: Vec<String>) -> StatusSnapshot {
        StatusSnapshot {
            cluster: "c".to_string(),
            cluster_name: None,
            coordinator: None,
            children: BTreeMap::new(),
            hosts: vec![],
            controller: None,
            local_only: false,
            decisioning: DecisioningStatus::default(),
            source: None,
            wedged,
        }
    }

    #[test]
    fn fabricated_telemetry_with_one_wedged_entry_renders_human_line_and_json_array() {
        let payload = serde_json::json!({
            "active_count": 0,
            "wedged": [
                {"model": "qwen4-35b", "host": "framework", "deployment": "qwen4-35b@framework",
                 "slots_exhausted_errors": 3, "seconds_since_last_error": 12.0}
            ]
        });
        assert_eq!(
            wedged_from_telemetry(&payload),
            vec!["qwen4-35b@framework".to_string()]
        );
        let snap = snapshot_with_wedged(wedged_from_telemetry(&payload));
        let human = render_status_human(&snap);
        assert!(
            human.contains("wedged: qwen4-35b@framework — slots stuck, 0 in flight"),
            "{human}"
        );
        assert_eq!(
            render_status_json(&snap)["wedged"],
            serde_json::json!(["qwen4-35b@framework"])
        );
    }

    #[test]
    fn empty_wedged_renders_no_line_and_json_empty_array() {
        let payload = serde_json::json!({"active_count": 0, "wedged": []});
        assert!(wedged_from_telemetry(&payload).is_empty());
        // An older router without the wedged field at all: not an error.
        assert!(wedged_from_telemetry(&serde_json::json!({})).is_empty());
        let snap = snapshot_with_wedged(Vec::new());
        assert!(!render_status_human(&snap).contains("wedged"));
        assert_eq!(render_status_json(&snap)["wedged"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn refused_endpoint_is_none_not_a_false_all_clear_or_alarm() {
        // Bind then release a port: connecting is refused, matching how an
        // unreachable router probe must yield no wedged data at all.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(fetch_wedged_deployments(&client, port).await, None);
    }

    #[tokio::test]
    async fn fake_telemetry_server_yields_wedged_deployments() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = r#"{"wedged":[{"deployment":"qwen4-35b@framework"}]}"#;
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            fetch_wedged_deployments(&client, port).await,
            Some(vec!["qwen4-35b@framework".to_string()])
        );
        server.await.unwrap();
    }
}
