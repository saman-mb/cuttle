//! Controller-owned download jobs. Downloads used to run inside the TUI
//! process, so quitting (or crashing) the TUI killed the download. The
//! controller daemon outlives the TUI, so it owns the job: the TUI submits an
//! `InstallPlan` over HTTP and polls the job for progress and outcome.

use crate::tui::browser::{BrowserOutcome, DownloadProgress, InstallPlan};
use serde_json::Value;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;

/// Runs an install plan to completion, streaming progress. Production wires
/// this to `tui::browser::execute_install_plan`; tests inject a stub.
pub type DownloadExecutor = Arc<
    dyn Fn(
            InstallPlan,
            UnboundedSender<DownloadProgress>,
        ) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<BrowserOutcome>> + Send>>
        + Send
        + Sync,
>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Done,
    Failed,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadJob {
    pub id: String,
    pub status: JobStatus,
    pub model_alias: String,
    pub target_host: String,
    pub progress: Option<DownloadProgress>,
    pub outcome: Option<BrowserOutcome>,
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
    pub fn submit(self: &Arc<Self>, plan: InstallPlan) -> Result<String, String> {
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

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DownloadProgress>();
        // Forward progress into the job record.
        let store1 = self.clone();
        let id1 = id.clone();
        tokio::spawn(async move {
            while let Some(p) = rx.recv().await {
                store1.set_progress(&id1, p);
            }
        });
        // Run the job itself.
        let fut = (self.executor)(plan, tx);
        let store2 = self.clone();
        let id2 = id.clone();
        tokio::spawn(async move {
            match fut.await {
                Ok(outcome) => {
                    store2.finish(&id2, JobStatus::Done, Some(outcome), None);
                }
                Err(e) => {
                    store2.finish(&id2, JobStatus::Failed, None, Some(e.to_string()));
                }
            }
        });
        Ok(id)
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

    fn set_progress(&self, id: &str, progress: DownloadProgress) {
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
        outcome: Option<BrowserOutcome>,
        error: Option<String>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(job) = inner.jobs.iter_mut().find(|j| j.id == id) {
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
            crate::tui::browser::execute_install_plan(plan, &client, progress_tx).await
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
    fn job_ids_are_unique() {
        let a = new_job_id();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = new_job_id();
        assert_ne!(a, b);
    }
}