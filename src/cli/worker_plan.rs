//! Read-only rolling upgrade preview. This path never calls the installer.
use crate::{modes, nodes, schema, upgrade};
use anyhow::{bail, ensure, Context, Result};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const PRECONDITIONS: &str = "Upgrade and restart the coordinator first. Before each worker, recheck capacity, drain active requests and confirm a rollback binary. Verify health and restore capacity before continuing.";

#[derive(Deserialize)]
struct Capacity {
    host_active: BTreeMap<String, u64>,
    pools: BTreeMap<String, Pool>,
}

#[derive(Deserialize)]
struct Pool {
    hardware_slots: u64,
    hosts: BTreeMap<String, Slots>,
}

#[derive(Deserialize)]
struct Slots {
    hardware_slots: u64,
}

#[derive(Serialize)]
struct Impact {
    lost_slots: u64,
    remaining_slots: u64,
}

#[derive(Serialize)]
struct Worker {
    host: String,
    current: Option<String>,
    status: &'static str,
    reason: &'static str,
    active_requests: Option<u64>,
    impact: BTreeMap<String, Impact>,
}

impl Capacity {
    // Only use the scheduler's own per-host totals. Placement counts can
    // double count models sharing an engine or ignore pool-specific limits.
    fn valid(&self) -> bool {
        !self.pools.is_empty()
            && self.pools.values().all(|pool| {
                pool.hosts
                    .values()
                    .try_fold(0u64, |n, s| n.checked_add(s.hardware_slots))
                    == Some(pool.hardware_slots)
            })
    }

    fn impact(&self, host: &str) -> BTreeMap<String, Impact> {
        self.pools
            .iter()
            .map(|(name, pool)| {
                let lost_slots = pool.hosts.get(host).map_or(0, |s| s.hardware_slots);
                (
                    name.clone(),
                    Impact {
                        lost_slots,
                        remaining_slots: pool.hardware_slots - lost_slots,
                    },
                )
            })
            .collect()
    }
}

fn stable_version(input: &str) -> Option<(u64, u64, u64)> {
    let (a, b, c) = upgrade::parse_version(input)?;
    (input.strip_prefix('v').unwrap_or(input) == format!("{a}.{b}.{c}")).then_some((a, b, c))
}

fn matches_enrollment(url: &str, agent: &nodes::EnrolledAgent) -> bool {
    !agent.agent_token.trim().is_empty()
        && url.trim_end_matches('/') == agent.agent_url.trim_end_matches('/')
        && reqwest::Url::parse(url).is_ok_and(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.has_host()
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        })
}

async fn inspect(
    host: String,
    agent: Option<&nodes::EnrolledAgent>,
    capacity: Option<&Capacity>,
    target: (u64, u64, u64),
) -> Worker {
    let active_requests = capacity.and_then(|c| c.host_active.get(&host)).copied();
    let impact = capacity.map(|c| c.impact(&host)).unwrap_or_default();
    let mut worker = Worker {
        host,
        active_requests,
        impact,
        current: None,
        status: "unmanaged",
        reason: "Missing or mismatched enrollment. Check pairing manually.",
    };
    let Some(agent) = agent else { return worker };
    let Some(fp) =
        nodes::fetch_agent_fingerprint(agent.agent_url.clone(), agent.agent_token.clone()).await
    else {
        worker.status = "offline";
        worker.reason = "Could not read the authenticated worker fingerprint.";
        return worker;
    };
    let current = fp["version"].as_str().and_then(stable_version);
    worker.current = current.map(|(a, b, c)| format!("{a}.{b}.{c}"));
    (worker.status, worker.reason) = match current {
        None => ("blocked", "Unknown worker version. Check it manually."),
        Some(v) if v > target => ("blocked", "Worker is newer. Upgrade the coordinator first."),
        _ if !fp["target"].as_str().is_some_and(upgrade::supported_target) => (
            "unsupported",
            "Missing or unsupported release target. Check the platform manually.",
        ),
        Some(v) if v == target => ("current", "Already at the target version."),
        _ if active_requests.is_none() => (
            "blocked",
            "Worker capacity or lease count is unavailable. Check the coordinator router.",
        ),
        _ if worker
            .impact
            .values()
            .any(|i| i.lost_slots > 0 && i.remaining_slots == 0) =>
        {
            (
                "blocked",
                "Removing this worker would leave a pool with no capacity.",
            )
        }
        _ if active_requests == Some(0) => ("upgrade", "Idle. Recheck before upgrading."),
        _ => ("upgrade", "Wait for active requests to drain first."),
    };
    worker
}

async fn plan(
    path: Option<PathBuf>,
    selected: Vec<String>,
    version: Option<String>,
) -> Result<Vec<Worker>> {
    let target =
        stable_version(upgrade::VERSION).context("Coordinator requires a stable release")?;
    if let Some(version) = version {
        ensure!(
            stable_version(&version) == Some(target),
            "Use the coordinator version {} or upgrade the coordinator first",
            upgrade::VERSION
        );
    }
    let path = super::site_or_default(path).map_err(anyhow::Error::msg)?;
    let site = schema::load_and_validate(&path)
        .map_err(|_| anyhow::anyhow!("Cannot read a valid cluster configuration"))?;
    let remotes: BTreeMap<_, _> = site
        .hosts_map()
        .context("No configured hosts")?
        .iter()
        .filter_map(|(key, cfg)| {
            let name = key.as_str()?;
            (!crate::model_get::host_is_local_in_site(&site, name)).then(|| {
                (
                    name,
                    cfg.get("agent_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default(),
                )
            })
        })
        .collect();
    let selected: BTreeSet<_> = selected.into_iter().collect();
    for host in &selected {
        if !remotes.contains_key(host.as_str()) {
            bail!("Not a configured remote worker: {host:?}");
        }
    }
    ensure!(!remotes.is_empty(), "No configured remote workers");
    let registry = nodes::load_enrolled_agents()
        .map_err(|_| anyhow::anyhow!("Cannot read the worker registry"))?;
    let capacity = modes::capacity_snapshot(&site)
        .await
        .ok()
        .and_then(|cap| serde_json::from_value::<Capacity>(cap).ok())
        .filter(Capacity::valid);
    let probes = remotes
        .into_iter()
        .filter(|(name, _)| selected.is_empty() || selected.contains(*name))
        .map(|(name, url)| {
            let agent = registry.get(name).filter(|a| matches_enrollment(url, a));
            inspect(name.into(), agent, capacity.as_ref(), target)
        });
    Ok(stream::iter(probes).buffered(8).collect().await)
}

pub(super) async fn run(
    path: Option<PathBuf>,
    selected: Vec<String>,
    version: Option<String>,
    json: bool,
) -> i32 {
    let workers = match plan(path, selected, version).await {
        Ok(workers) => workers,
        Err(e) => {
            if json {
                println!(
                    "{}",
                    json!({"dry_run":true,"target":upgrade::VERSION,"order":[],"workers":[],"error":e.to_string()})
                );
            } else {
                eprintln!("error: {e}");
            }
            return 1;
        }
    };
    let mut candidates: Vec<_> = workers.iter().filter(|w| w.status == "upgrade").collect();
    candidates.sort_by_key(|w| (w.active_requests, &w.host));
    let order: Vec<_> = candidates.iter().map(|w| w.host.as_str()).collect();
    let blocked = workers
        .iter()
        .any(|w| !matches!(w.status, "upgrade" | "current"));
    if json {
        println!(
            "{}",
            json!({
                "dry_run":true, "target":upgrade::VERSION, "order":order,
                "workers":workers, "preconditions":PRECONDITIONS
            })
        );
    } else {
        println!(
            "Worker upgrade dry run to {} (no changes)",
            upgrade::VERSION
        );
        for w in &workers {
            let active = w
                .active_requests
                .map(|n| n.to_string())
                .unwrap_or_else(|| "unknown".into());
            println!(
                "{}  {}  {}  active {}  {}",
                w.host,
                w.current.as_deref().unwrap_or("unknown"),
                w.status,
                active,
                w.reason
            );
            for (pool, impact) in &w.impact {
                if impact.lost_slots > 0 {
                    println!(
                        "  {pool}  {} slots lost, {} remaining",
                        impact.lost_slots, impact.remaining_slots
                    );
                }
            }
        }
        println!(
            "Proposed order  {}",
            if order.is_empty() {
                "none".into()
            } else {
                order.join(" -> ")
            }
        );
        println!("{PRECONDITIONS}");
    }
    i32::from(blocked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn worker_flags_cannot_trigger_a_local_upgrade() {
        let parses = |args: &[&str]| {
            super::super::Cli::try_parse_from(
                ["cuttle", "upgrade"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .is_ok()
        };
        for args in [
            &["--workers"][..],
            &["--dry-run"],
            &["--json"],
            &["--host", "alpha"],
            &["--cluster", "a.yaml"],
            &["--workers", "--dry-run", "--check"],
            &["--workers", "--dry-run", "--rollback"],
        ] {
            assert!(!parses(args), "{args:?}");
        }
        for args in [
            &[][..],
            &["--version", "1.2.3"],
            &["--check"],
            &["--rollback"],
            &["--workers", "--dry-run"],
        ] {
            assert!(parses(args), "{args:?}");
        }
    }

    #[test]
    fn stable_release_syntax_only() {
        assert_eq!(stable_version("v1.2.3"), Some((1, 2, 3)));
        for version in [
            "vv1.2.3",
            " 1.2.3",
            "1.2.3.4",
            "1.2",
            "1.2.3-rc1",
            "1.2.03",
            "1.2.3+git",
        ] {
            assert!(stable_version(version).is_none());
        }
    }
}
