//! One refresh path after a cluster.yaml write: render every projection, reload
//! the router and controller, and restart the supervised LiteLLM child when
//! `litellm.yaml` actually changed.
//!
//! Tier-only edits often leave `litellm.yaml` byte-identical. Those skip the
//! LiteLLM restart. A restart only signals the `cuttle-litellm` child whose
//! `--config` is this cluster's rendered file, so applying a different
//! cluster cannot take down another stack.

use anyhow::{anyhow, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::daemon::{cluster_ports, default_children, Daemon};
use crate::proc;
use crate::render::render_all;
use crate::schema::load_and_validate;

const LITELLM_CHILD: &str = "cuttle-litellm";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LitellmRestart {
    /// No matching supervised child, or binary missing — never stopped anything.
    Skipped,
    Restarted,
    /// Stopped the owned child and start failed; proxy may be down.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub controller_reloaded: bool,
    pub router_reloaded: bool,
    pub litellm_restarted: bool,
    /// True when we stopped the owned LiteLLM child and it did not come back.
    pub litellm_restart_failed: bool,
    pub litellm_changed: bool,
}

pub async fn apply_rendered_cluster(cluster_path: &Path) -> Result<ApplyReport> {
    let site = load_and_validate(cluster_path)?;
    let rendered = rendered_dir(cluster_path);
    let litellm_path = rendered.join("litellm.yaml");
    let previous = fs::read(&litellm_path).ok();
    render_all(&site, &rendered)?;
    let current = fs::read(&litellm_path)
        .map_err(|e| anyhow!("rendered {} is unreadable: {e}", litellm_path.display()))?;
    let litellm_changed = previous.as_deref() != Some(current.as_slice());

    let (router_port, controller_port, _) = cluster_ports(Some(cluster_path));
    let client = reqwest::Client::builder().no_proxy().build()?;
    let controller_reloaded = post_reload(&client, controller_port).await;
    let router_reloaded = post_reload(&client, router_port).await;

    let restart = if litellm_changed {
        let cluster = cluster_path.to_path_buf();
        let rendered_for_restart = rendered.clone();
        tokio::task::spawn_blocking(move || restart_owned_litellm(&cluster, &rendered_for_restart))
            .await
            .unwrap_or(LitellmRestart::Skipped)
    } else {
        LitellmRestart::Skipped
    };

    Ok(ApplyReport {
        controller_reloaded,
        router_reloaded,
        litellm_restarted: matches!(restart, LitellmRestart::Restarted),
        litellm_restart_failed: matches!(restart, LitellmRestart::Failed),
        litellm_changed,
    })
}

fn rendered_dir(cluster_path: &Path) -> PathBuf {
    cluster_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("rendered")
}

async fn post_reload(client: &reqwest::Client, port: u16) -> bool {
    if port == 0 {
        return false;
    }
    client
        .post(format!("http://127.0.0.1:{port}/reload"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .is_ok_and(|resp| resp.status().is_success())
}

/// Stop and start only the LiteLLM child, using the daemon's existing
/// single-child stop/start. Distinguishes "never touched" from "stopped and
/// failed to come back" so UIs do not use the same copy for both.
fn restart_owned_litellm(cluster_path: &Path, rendered_dir: &Path) -> LitellmRestart {
    let (router_port, controller_port, litellm_port) = cluster_ports(Some(cluster_path));
    let children = default_children(
        cluster_path,
        rendered_dir,
        router_port,
        controller_port,
        litellm_port,
    );
    let Some(child) = children.into_iter().find(|c| c.name == LITELLM_CHILD) else {
        return LitellmRestart::Skipped;
    };
    if !owned_litellm_uses(&child) {
        return LitellmRestart::Skipped;
    }
    let binary_ready = child
        .argv
        .first()
        .is_some_and(|bin| proc::check_binary_exists(bin));
    if !binary_ready {
        return LitellmRestart::Skipped;
    }
    let daemon = Daemon::new(cluster_path, Some(vec![child]), rendered_dir);
    let _ = daemon.stop_children();
    if daemon.start_children(25.0).error.is_none() {
        LitellmRestart::Restarted
    } else {
        LitellmRestart::Failed
    }
}

fn owned_litellm_uses(child: &crate::daemon::Child) -> bool {
    let Some(info) = proc::adopt(LITELLM_CHILD) else {
        return false;
    };
    match (config_arg(&info.argv), config_arg(&child.argv)) {
        (Some(live), Some(expected)) => same_path(live, expected),
        _ => false,
    }
}

fn config_arg(argv: &[String]) -> Option<&str> {
    argv.windows(2)
        .find(|pair| pair[0] == "--config")
        .map(|pair| pair[1].as_str())
}

fn same_path(left: &str, right: &str) -> bool {
    let left_path = PathBuf::from(left);
    let right_path = PathBuf::from(right);
    match (fs::canonicalize(&left_path), fs::canonicalize(&right_path)) {
        (Ok(left_abs), Ok(right_abs)) => left_abs == right_abs,
        _ => left_path == right_path,
    }
}
