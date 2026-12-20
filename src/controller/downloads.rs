//! Controller-owned download jobs. Downloads used to run inside the TUI
//! process, so quitting (or crashing) the TUI killed the download. The
//! controller daemon outlives the TUI, so it owns the job: the TUI submits an
//! `InstallRequest` over HTTP and polls the job for progress and outcome.

use crate::model_get::install::{InstallOutcome, InstallProgress, InstallRequest};
use serde_json::Value;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;

/// Runs an install plan to completion, streaming progress. Production wires
/// this to `model_get::install::execute_install_plan`; tests inject a stub.
pub type DownloadExecutor = Arc<
    dyn Fn(
            InstallRequest,
            UnboundedSender<InstallProgress>,
        ) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<InstallOutcome>> + Send>>
        + Send
        + Sync,
>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }
}

/// Result of [`DownloadStore::cancel`].
#[derive(Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The job was running and its executor task was aborted.
    Cancelled,
    /// No job with that id exists.
    NotFound,
    /// The job already finished (done/failed) or was already cancelled.
    NotRunning,
}

#[derive(Debug, Clone)]
pub struct DownloadJob {
    pub id: String,
    pub status: JobStatus,
    pub model_alias: String,
    pub target_host: String,
    pub progress: Option<InstallProgress>,
    pub outcome: Option<InstallOutcome>,
    pub error: Option<String>,
    pub created_at: SystemTime,
}

impl DownloadJob {
    fn to_json(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "status": self.status.as_str(),
            "model_alias": self.model_alias,
            "target_host": self.target_host,
            "progress": self.progress.as_ref().and_then(|p| serde_json::to_value(p).ok()),
            "outcome": self.outcome.as_ref().and_then(|o| serde_json::to_value(o).ok()),
            "error": self.error,
            "created_at": self
                .created_at
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        })
    }
}

#[derive(Default)]
struct StoreInner {
    jobs: Vec<DownloadJob>,
    active: Option<String>,
    /// Executor tasks by job id, kept so `cancel` can abort a running job.
    handles: HashMap<String, tokio::task::JoinHandle<()>>,
}

/// Shared download job state for the controller daemon. One job runs at a
/// time; finished jobs stay listed until the daemon restarts.
pub struct DownloadStore {
    inner: Mutex<StoreInner>,
    executor: DownloadExecutor,
}

impl DownloadStore {
    pub fn new(executor: DownloadExecutor) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(StoreInner::default()),
            executor,
        })
    }

    /// Submits a plan for execution. Returns the job id, or Err with the id of
    /// the job already running (one download at a time keeps disk and
    /// cluster.yaml mutations serialized).
    pub fn submit(self: &Arc<Self>, plan: InstallRequest) -> Result<String, String> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(active) = &inner.active {
            return Err(active.clone());
        }
        let id = new_job_id();
        let job = DownloadJob {
            id: id.clone(),
            status: JobStatus::Running,
            model_alias: plan.model_alias.clone(),
            target_host: plan.target_host.clone(),
            progress: None,
            outcome: None,
            error: None,
            created_at: SystemTime::now(),
        };
        inner.jobs.push(job);
        inner.active = Some(id.clone());
        drop(inner);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<InstallProgress>();
        // Forward progress into the job record.
        let store1 = self.clone();
        let id1 = id.clone();
        tokio::spawn(async move {
            while let Some(p) = rx.recv().await {
                store1.set_progress(&id1, p);
            }
        });
        // Run the job itself. The handle is kept so `cancel` can abort it.
        let fut = (self.executor)(plan, tx);
        let store2 = self.clone();
        let id2 = id.clone();
        let handle = tokio::spawn(async move {
            match fut.await {
                Ok(outcome) => {
                    if outcome.ok {
                        store2.finish(&id2, JobStatus::Done, Some(outcome), None);
                    } else {
                        let error = outcome.message.clone();
                        store2.finish(&id2, JobStatus::Failed, Some(outcome), Some(error));
                    }
                }
                Err(e) => {
                    store2.finish(&id2, JobStatus::Failed, None, Some(e.to_string()));
                }
            }
        });
        self.inner.lock().unwrap().handles.insert(id.clone(), handle);
        Ok(id)
    }

    /// Cancels a running job: aborts its executor task and marks it
    /// `cancelled`. Finished jobs are not revived; cancelling twice is a
    /// no-op error (`NotRunning`).
    pub fn cancel(&self, id: &str) -> CancelOutcome {
        let handle = {
            let mut inner = self.inner.lock().unwrap();
            match inner.jobs.iter_mut().find(|j| j.id == id) {
                None => return CancelOutcome::NotFound,
                Some(job) => {
                    if job.status != JobStatus::Running {
                        return CancelOutcome::NotRunning;
                    }
                    job.status = JobStatus::Cancelled;
                }
            }
            if inner.active.as_deref() == Some(id) {
                inner.active = None;
            }
            inner.handles.remove(id)
        };
        if let Some(handle) = handle {
            handle.abort();
        }
        CancelOutcome::Cancelled
    }

    pub fn list_json(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        serde_json::json!({
            "active": inner.active.clone(),
            "jobs": inner.jobs.iter().map(|j| j.to_json()).collect::<Vec<_>>(),
        })
    }

    pub fn get_json(&self, id: &str) -> Option<Value> {
        let inner = self.inner.lock().unwrap();
        inner.jobs.iter().find(|j| j.id == id).map(|j| j.to_json())
    }

    fn set_progress(&self, id: &str, progress: InstallProgress) {
        if let Some(job) = self
            .inner
            .lock()
            .unwrap()
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
        {
            job.progress = Some(progress);
        }
    }

    fn finish(
        &self,
        id: &str,
        status: JobStatus,
        outcome: Option<InstallOutcome>,
        error: Option<String>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        inner.handles.remove(id);
        if let Some(job) = inner.jobs.iter_mut().find(|j| j.id == id) {
            // A concurrent `cancel` already terminalized the job; do not
            // overwrite its status with the aborted task's result.
            if job.status == JobStatus::Cancelled {
                return;
            }
            job.status = status;
            job.outcome = outcome;
            job.error = error;
        }
        if inner.active.as_deref() == Some(id) {
            inner.active = None;
        }
    }
}

fn new_job_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let rand: u16 = std::process::id() as u16;
    format!("dl-{millis:x}-{rand:04x}")
}

/// Production executor: the same pipeline the TUI used to run in-process.
pub fn default_executor() -> DownloadExecutor {
    Arc::new(|plan, progress_tx| {
        Box::pin(async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                .build()
                .map_err(|e| anyhow::anyhow!("http client: {e}"))?;
            crate::model_get::install::execute_install_plan(plan, &client, progress_tx).await
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_status_strings() {
        assert_eq!(JobStatus::Running.as_str(), "running");
        assert_eq!(JobStatus::Done.as_str(), "done");
        assert_eq!(JobStatus::Failed.as_str(), "failed");
    }

    #[test]
    fn cancelled_status_string() {
        assert_eq!(JobStatus::Cancelled.as_str(), "cancelled");
    }

    #[tokio::test]
    async fn cancel_aborts_running_job_and_marks_cancelled() {
        let store = DownloadStore::new(Arc::new(|_plan, _tx| {
            Box::pin(async {
                // Never completes on its own; only a cancel can end it.
                std::future::pending::<anyhow::Result<InstallOutcome>>().await
            })
        }));
        let plan = InstallRequest {
            model_alias: "m".into(),
            model_id: "m".into(),
            target_host: "h".into(),
            engine: "e".into(),
            quant: "Q4_K_M".into(),
            format: "gguf".into(),
            dest_path: None,
            download_bytes: 0,
            disk_free_bytes: None,
            estimated_memory_gb: 1.0,
            context: 4096,
            tiers: vec![],
            missing_engine: false,
            bandwidth_refused: false,
            cluster_path: None,
            controller_port: 0,
            router_port: 0,
            gateway_key: None,
            hub_plan: crate::model_get::InstallPlan {
                model_name: "m".into(),
                model_id: "m".into(),
                format: crate::model_get::ModelFormat::Gguf,
                quant: None,
                target_host: "h".into(),
                target_host_is_local: true,
                engine: crate::model_get::TargetEngine::LlamaCpp,
                backend_key: "llama_cpp".into(),
                download_bytes: 0,
                estimated_memory_gb: 1.0,
                context: 4096,
                available_disk_bytes: None,
                host_memory_gb: None,
                host_ceiling_gb: None,
                missing_engine: None,
                existing_engine_path: None,
                dest_path: std::path::PathBuf::from("/tmp/x"),
                files: vec![],
                source: crate::model_get::ModelSource::HuggingFace {
                    repo_id: "m".into(),
                    revision: "main".into(),
                    files: vec![],
                    primary_file: "x.gguf".into(),
                },
                tier: None,
                parameters_raw: None,
                is_embedding: false,
                warnings: vec![],
            },
            hub_config: None,
        };
        let id = store.submit(plan).unwrap();
        assert_eq!(store.cancel(&id), CancelOutcome::Cancelled);
        assert_eq!(store.cancel(&id), CancelOutcome::NotRunning);
        assert_eq!(store.cancel("nope"), CancelOutcome::NotFound);
        let job = store.get_json(&id).unwrap();
        assert_eq!(job["status"], "cancelled");
        let list = store.list_json();
        assert!(list["active"].is_null());
    }

    #[test]
    fn job_ids_are_unique() {
        let a = new_job_id();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = new_job_id();
        assert_ne!(a, b);
    }
}