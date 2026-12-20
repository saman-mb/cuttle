//! Shared controller, CLI and interactive model installation.
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

use super::{ApplyOptions, DownloadOutcome, HubConfig, InstallPlan, VerifyOutcome};
use crate::apply::ApplyReport;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallRequest {
    pub model_alias: String,
    pub model_id: String,
    pub target_host: String,
    pub engine: String,
    pub quant: String,
    pub format: String,
    pub dest_path: Option<PathBuf>,
    pub download_bytes: u64,
    pub disk_free_bytes: Option<u64>,
    pub estimated_memory_gb: f64,
    pub context: u64,
    pub tiers: Vec<String>,
    pub missing_engine: bool,
    pub bandwidth_refused: bool,
    pub cluster_path: Option<PathBuf>,
    pub controller_port: u16,
    pub router_port: u16,
    #[serde(skip)]
    pub gateway_key: Option<String>,
    pub hub_plan: crate::model_get::InstallPlan,
    pub hub_config: Option<crate::model_get::HubConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: f64,
    pub status: String,
    pub phase_step: usize, // 0=download, 1=place/apply, 2=verify
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallOutcome {
    #[serde(default)]
    pub stages: InstallStages,
    pub ok: bool,
    pub model_alias: String,
    pub target_host: String,
    pub engine: String,
    pub message: String,
    /// True when rendered `litellm.yaml` changed and the supervised LiteLLM
    /// child was not restarted (skipped — never stopped). Install is on disk;
    /// the proxy route is not live yet.
    pub litellm_pending: bool,
    /// True when LiteLLM was stopped and failed to come back; proxy may be down.
    pub litellm_restart_failed: bool,
    pub verified: bool,
    pub sample_reply: Option<String>,
    pub measured_tps: Option<f64>,
    pub backup_path: Option<PathBuf>,
}


#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    NotRun,
    Passed,
    Failed,
    Pending,
    Skipped,
    Offline,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallStages {
    pub download: Stage,
    pub placement: Stage,
    pub activation: Stage,
    pub verification: Stage,
}

impl InstallOutcome {
    fn for_plan(plan: &InstallPlan) -> Self {
        Self {
            model_alias: plan.model_name.clone(),
            target_host: plan.target_host.clone(),
            engine: plan.backend_key.clone(),
            ..Default::default()
        }
    }

    fn failed(plan: &InstallPlan, downloaded: bool, message: String) -> Self {
        Self {
            message,
            stages: InstallStages {
                download: if downloaded { Stage::Passed } else { Stage::Failed },
                placement: if downloaded { Stage::Failed } else { Stage::NotRun },
                ..Default::default()
            },
            ..Self::for_plan(plan)
        }
    }
}

pub async fn execute_install_plan(
    plan: InstallRequest,
    client: &reqwest::Client,
    progress_tx: mpsc::UnboundedSender<InstallProgress>,
) -> Result<InstallOutcome> {
    let cfg = plan.hub_config.clone().unwrap_or_default();
    let hub_client = if plan.hub_config.is_some() {
        crate::model_get::hub_http_client(&cfg).unwrap_or_else(|_| client.clone())
    } else {
        client.clone()
    };
    let cluster_path = plan
        .cluster_path
        .clone()
        .ok_or_else(|| anyhow!("No cluster.yaml path available to save model placement"))?;
    let site = crate::schema::load_and_validate(&cluster_path)?;

    let mut inner = plan.hub_plan.clone();
    if !matches!(inner.source, crate::model_get::ModelSource::Ollama { .. })
        && (inner.files.is_empty() || inner.files.iter().any(|f| f.size_bytes == 0))
        && !cfg.offline
    {
        if let Ok(details) =
            crate::model_get::fetch_model_details(&hub_client, &cfg, &inner.model_id).await
        {
            if let Ok(resolved) = crate::model_get::resolved_from_summary(
                &inner.model_id,
                &details,
                inner.quant.as_deref(),
            ) {
                let opts = crate::model_get::PlanOptions {
                    target_host: Some(inner.target_host.clone()),
                    engine: Some(inner.engine),
                    model_name: Some(inner.model_name.clone()),
                    context: Some(inner.context),
                    tier: inner.tier.clone(),
                };
                if let Ok(rebuilt) =
                    crate::model_get::build_install_plan(&cfg, &resolved, Some(&site), &opts)
                {
                    inner = rebuilt;
                }
            }
        }
    }

    let _ = progress_tx.send(InstallProgress {
        downloaded_bytes: 0,
        total_bytes: inner.download_bytes,
        bytes_per_sec: 0.0,
        status: format!("Checking engine {}...", inner.engine),
        phase_step: 0,
    });

    let engine_outcome = crate::model_get::ensure_engine_installed(
        &hub_client,
        &cfg,
        &inner,
        Some(&site),
    )
    .await?;
    let engine_binary = match &engine_outcome {
        crate::model_get::EngineEnsureOutcome::Installed { path, .. } => Some(path.clone()),
        crate::model_get::EngineEnsureOutcome::AlreadyPresent { path, .. } => path.clone(),
        crate::model_get::EngineEnsureOutcome::GuidanceRequired { info } => {
            return Err(anyhow!("{}", info.guidance));
        }
    };

    let (mg_tx, mut mg_rx) = mpsc::unbounded_channel::<crate::model_get::DownloadProgress>();
    let fwd_tx = progress_tx.clone();
    let fwd = tokio::spawn(async move {
        while let Some(p) = mg_rx.recv().await {
            let _ = fwd_tx.send(InstallProgress {
                downloaded_bytes: p.downloaded_bytes,
                total_bytes: p.total_bytes,
                bytes_per_sec: p.bytes_per_sec,
                status: format!(
                    "{} ({}/{}) · {}",
                    p.file, p.file_index, p.total_files, p.status
                ),
                phase_step: 0,
            });
        }
    });

    let dl = match crate::model_get::download_plan_weights(&hub_client, &cfg, &inner, Some(mg_tx)).await {
        Ok(dl) => dl,
        Err(e) => return Ok(InstallOutcome::failed(&inner, false, format!("Download failed: {e:#}"))),
    };
    let _ = fwd.await;

    let opts = install_options(plan.controller_port, plan.router_port, engine_binary, false);
    let verification = if opts.controller_url.is_none() && opts.router_url.is_none() {
        Verification::Offline
    } else {
        Verification::Probe
    };
    finish_install(
        &cfg, &mut inner, &dl, &cluster_path, &opts,
        plan.tiers.get(1..).unwrap_or_default(), verification, Some(&progress_tx),
    ).await
}

pub(crate) fn install_options(
    controller: u16, router: u16, engine_binary: Option<PathBuf>, supervise: bool,
) -> ApplyOptions {
    let url = |port| (port > 0 && crate::daemon::port_in_use(port))
        .then(|| format!("http://127.0.0.1:{port}"));
    ApplyOptions {
        controller_url: url(controller),
        router_url: url(router),
        engine_binary,
        start_supervised_if_no_controller: supervise,
        load_wait_ms: if supervise { 90_000 } else { 15_000 },
        ..Default::default()
    }
}

pub(crate) enum Verification {
    Probe,
    WorkerReceipt,
    Skip,
    Offline,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn finish_install(
    cfg: &HubConfig,
    plan: &mut InstallPlan,
    download: &DownloadOutcome,
    path: &Path,
    opts: &ApplyOptions,
    extra_tiers: &[String],
    verification: Verification,
    progress: Option<&mpsc::UnboundedSender<InstallProgress>>,
) -> Result<InstallOutcome> {
    let notify = |phase_step, status: &str| {
        if let Some(tx) = progress {
            let _ = tx.send(InstallProgress {
                downloaded_bytes: download.total_bytes,
                total_bytes: download.total_bytes,
                bytes_per_sec: 0.0,
                status: status.to_owned(),
                phase_step,
            });
        }
    };
    notify(1, "Placing model and applying cluster.yaml...");
    if download.actual_memory_gb > 0.0 {
        plan.estimated_memory_gb = download.actual_memory_gb;
    }
    if download.actual_context > 0 {
        plan.context = download.actual_context;
    }
    let placement = match super::apply::place_with_tiers(cfg, plan, download, path, opts, extra_tiers).await {
        Ok(placement) => placement,
        Err(e) => return Ok(InstallOutcome::failed(plan, true, format!("Downloaded, placement failed: {e:#}"))),
    };
    notify(2, "Checking inference...");
    let verification = match verification {
        Verification::Probe => {
            let verify = async {
                let site = crate::schema::load_and_validate(path)?;
                let client = super::hub::local_client()?;
                super::load_and_verify(&client, plan, &placement, &site, opts).await
            }.await;
            match verify {
                Ok(VerifyOutcome { completion_ok: true, response_preview, .. }) =>
                    (Stage::Passed, response_preview, None),
                Ok(v) => (Stage::Failed, None, v.error),
                Err(e) => (Stage::Failed, None, Some(e.to_string())),
            }
        }
        Verification::Skip => (Stage::Skipped, None, None),
        Verification::Offline => (Stage::Offline, None, None),
        Verification::WorkerReceipt => (Stage::Passed, None, None),
    };
    let (status, preview, error) = verification;
    let mut result = install_result(
        InstallOutcome::for_plan(plan),
        opts, placement.activation.as_ref(), status, error,
    );
    result.sample_reply = preview;
    result.backup_path = placement.change.backup;
    Ok(result)
}

fn install_result(
    mut result: InstallOutcome,
    opts: &ApplyOptions,
    report: Option<&ApplyReport>,
    verification: Stage,
    error: Option<String>,
) -> InstallOutcome {
    result.stages.download = Stage::Passed;
    result.stages.placement = Stage::Passed;
    result.stages.verification = verification;
    result.verified = verification == Stage::Passed;
    let mut message = format!("Downloaded and placed {}", result.model_alias);
    result.stages.activation = match report {
        Some(r) if r.litellm_restart_failed => {
            result.litellm_restart_failed = true;
            message.push_str(". LiteLLM restart failed, run cuttle apply");
            Stage::Failed
        }
        Some(r) if (opts.controller_url.is_some() && !r.controller_reloaded)
            || (opts.router_url.is_some() && !r.router_reloaded) => {
            for (service, configured, reloaded, status) in [
                ("controller", opts.controller_url.is_some(), r.controller_reloaded, r.controller_http_status),
                ("router", opts.router_url.is_some(), r.router_reloaded, r.router_http_status),
            ] {
                if configured && !reloaded {
                    let reason = status.map(|code| format!("HTTP {code}")).unwrap_or_else(|| "unreachable".into());
                    message.push_str(&format!(". {service} reload failed ({reason})"));
                }
            }
            message.push_str(", run cuttle apply");
            Stage::Failed
        }
        Some(r) if r.controller_reloaded && r.router_reloaded
            && (!r.litellm_changed || r.litellm_restarted) => {
            message.push_str(". Activated");
            Stage::Passed
        }
        _ => {
            result.litellm_pending = report.is_some_and(|r| r.litellm_changed && !r.litellm_restarted);
            message.push_str(". Activation pending, run cuttle apply");
            Stage::Pending
        }
    };
    match verification {
        Stage::Passed => message.push_str(". Inference verified"),
        Stage::Skipped => message.push_str(". Verification skipped by request"),
        Stage::Offline => message.push_str(". Verification deferred while offline"),
        Stage::Failed => message.push_str(&format!(". Verification failed: {}", error.as_deref().unwrap_or("invalid response"))),
        _ => {}
    }
    result.ok = result.stages.activation != Stage::Failed && verification != Stage::Failed;
    result.message = message;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_activation_cannot_be_hidden_by_skip_or_direct_inference() {
        let report = ApplyReport {
            controller_reloaded: true,
            controller_http_status: Some(200),
            router_http_status: Some(200),
            router_reloaded: true,
            litellm_changed: true,
            litellm_restarted: false,
            litellm_restart_failed: true,
        };
        for check in [Stage::Skipped, Stage::Passed, Stage::Offline] {
            let out = install_result(Default::default(), &ApplyOptions::default(), Some(&report), check, None);
            assert!(!out.ok);
            assert_eq!(out.stages.activation, Stage::Failed);
            assert_eq!(out.stages.placement, Stage::Passed);
            assert_eq!(out.stages.verification, check);
            assert!(out.message.contains("cuttle apply"));
        }
    }

    #[test]
    fn manual_only_and_offline_placement_are_distinct_from_failed_verification() {
        for status in [Stage::Skipped, Stage::Offline, Stage::Passed, Stage::Failed] {
            let out = install_result(Default::default(), &ApplyOptions::default(), None, status, None);
            assert_eq!(out.ok, status != Stage::Failed);
            assert_eq!(out.verified, status == Stage::Passed);
            assert_eq!(out.stages.activation, Stage::Pending);
            assert_eq!(out.stages.verification, status);
            assert!(out.message.contains("pending"));
        }
    }
}
