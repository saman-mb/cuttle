//! One refresh path after a cluster.yaml write: render every projection, reload
//! the router and controller, and restart the supervised LiteLLM child when
//! `litellm.yaml` actually changed.
//!
//! Tier-only edits often leave `litellm.yaml` byte-identical. Those skip the
//! LiteLLM restart. A restart only signals the `cuttle-litellm` child whose
//! `--config` is this cluster's rendered file, so applying a different
//! cluster cannot take down another stack.

use anyhow::{ensure, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::daemon::{cluster_ports, default_children, Daemon};
use crate::proc;
use crate::render::render_all;
use crate::schema::{load_and_validate, Site};
use crate::cluster_edit::{self, EditLock};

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
    pub controller_http_status: Option<u16>,
    pub router_http_status: Option<u16>,
    pub router_reloaded: bool,
    pub litellm_restarted: bool,
    /// True when we stopped the owned LiteLLM child and it did not come back.
    pub litellm_restart_failed: bool,
    pub litellm_changed: bool,
}

/// Staged projections are private until every render and destination check
/// succeeds. If committing the source file fails, restore the previous set.
pub(crate) fn publish<T>(
    site: &Site,
    out: &Path,
    commit: impl FnOnce() -> Result<T>,
) -> Result<(T, Published)> {
    fs::create_dir_all(out)?;
    let staging = tempfile::tempdir_in(out)?;
    let staged = render_all(site, staging.path())?;
    let mut files = vec![];
    let mut changes = vec![];
    let mut litellm_changed = false;
    for file in staged {
        let name = file.file_name().context("missing render filename")?;
        let dest = out.join(name);
        files.push(dest.clone());
        let backup = if dest.try_exists()? {
            ensure!(dest.is_file(), "{} is not a file", dest.display());
            if fs::read(&dest)? == fs::read(&file)? {
                continue;
            }
            let previous = staging.path().join(format!("old-{}", changes.len()));
            fs::copy(&dest, &previous)?;
            Some(previous)
        } else {
            None
        };
        litellm_changed |= name == "litellm.yaml";
        changes.push((file, dest, backup));
    }

    let mut written = 0;
    let result = (|| {
        for (file, dest, _) in &changes {
            fs::rename(file, dest)?;
            written += 1;
        }
        commit()
    })();
    if let Err(err) = &result {
        for (_, dest, backup) in changes[..written].iter().rev() {
            let rollback = match backup {
                Some(old) => fs::rename(old, dest),
                None => fs::remove_file(dest),
            };
            rollback.with_context(|| format!("apply failed ({err}), could not restore {}. Run cuttle apply", dest.display()))?;
        }
    }
    Ok((result?, Published { files, litellm_changed, dir: out.to_owned() }))
}

pub(crate) struct Published {
    pub files: Vec<PathBuf>,
    pub litellm_changed: bool,
    dir: PathBuf,
}

pub(crate) fn rendered_dir(path: &Path) -> PathBuf {
    cluster_edit::parent(path).join("rendered")
}

/// Check the exact source text, including comments, under the same lock as
/// CLI edits. Save original dashboard text verbatim on explicit YAML edits.
pub(crate) fn save_draft(
    path: &Path,
    revision: &str,
    text: &str,
    in_place: bool,
) -> Result<(Option<PathBuf>, Published, Site)> {
    let _lock = EditLock::acquire(path)?;
    let current = fs::read_to_string(path)?;
    cluster_edit::check_revision(&current, revision)?;
    let previous = Site::from_value(path, serde_yaml_ng::from_str(&current)?)?;
    let site = cluster_edit::checked_site(path, &serde_yaml_ng::from_str(text)?, true)?;
    let (backup, published) = publish(&site, &rendered_dir(path), || {
        cluster_edit::write_locked(path, text, in_place)
    })?;
    Ok((backup, published, previous))
}

pub async fn apply_rendered_cluster(path: &Path) -> Result<ApplyReport> {
    let (published, site) = {
        let _lock = EditLock::acquire(path)?;
        let site = load_and_validate(path)?;
        let (_, published) = publish(&site, &rendered_dir(path), || Ok(()))?;
        (published, site)
    };
    published.activate_local(&site).await
}

impl Published {
    pub(crate) async fn activate_local(&self, prior: &Site) -> Result<ApplyReport> {
        let (router, controller, _) = cluster_ports(Some(&prior.path));
        self.activate(
            prior,
            Some(&format!("http://127.0.0.1:{controller}")),
            Some(&format!("http://127.0.0.1:{router}")),
        ).await
    }

    pub(crate) async fn activate(
        &self,
        prior: &Site,
        controller: Option<&str>,
        router: Option<&str>,
    ) -> Result<ApplyReport> {
        let client = reqwest::Client::builder().no_proxy()
            .redirect(reqwest::redirect::Policy::none()).build()?;
        let request = |url: &str| client.post(format!("{}/reload", url.trim_end_matches('/')));
        let controller_http_status = match controller {
            Some(url) => post_reload(crate::credentials::controller(request(url), Some(&prior.path))).await,
            None => None,
        };
        let router_http_status = match router {
            Some(url) => post_reload(crate::credentials::router(request(url), prior)).await,
            None => None,
        };
        let restart = if self.litellm_changed {
            let cluster = prior.path.clone();
            let rendered = self.dir.clone();
            tokio::task::spawn_blocking(move || restart_owned_litellm(&cluster, &rendered))
                .await.unwrap_or(LitellmRestart::Failed)
        } else {
            LitellmRestart::Skipped
        };
        Ok(ApplyReport {
            controller_reloaded: controller_http_status.is_some_and(|code| (200..300).contains(&code)),
            router_reloaded: router_http_status.is_some_and(|code| (200..300).contains(&code)),
            controller_http_status,
            router_http_status,
            litellm_restarted: matches!(restart, LitellmRestart::Restarted),
            litellm_restart_failed: matches!(restart, LitellmRestart::Failed),
            litellm_changed: self.litellm_changed,
        })
    }
}

async fn post_reload(request: reqwest::RequestBuilder) -> Option<u16> {
    let response = request.timeout(Duration::from_secs(10)).send().await.ok()?;
    Some(response.status().as_u16())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_source_write_restores_rendered_files() {
        let site = load_and_validate(Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/ollama-only/cluster.yaml")).unwrap();
        let out = tempfile::tempdir().unwrap();
        let last_good = out.path().join("litellm.yaml");
        fs::write(&last_good, "last good").unwrap();
        let result = publish(&site, out.path(), || -> Result<()> {
            anyhow::bail!("injected disk write failure")
        });
        assert!(result.err().unwrap().to_string().contains("injected disk"));
        assert_eq!(fs::read_to_string(last_good).unwrap(), "last good");
        assert!(!out.path().join("controller.json").exists());
    }
}
