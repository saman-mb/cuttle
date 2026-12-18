//! Session-owned worker ledger. Clients own dispatch and verify the actual diff.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, fs, path::PathBuf};

#[derive(Debug, Clone, clap::Args)]
pub struct Args {
    #[arg(value_parser=["start","claim","started","unclaimed","ended","retry","verify","block","pause","resume","inspect","status"])]
    action: String,
    /// Stable session identifier. Supply action data as JSON on stdin.
    #[arg(long)]
    run: String,
}
#[derive(Serialize, Deserialize)]
struct Queue {
    project: PathBuf,
    pool: String,
    slots: usize,
    tasks: Vec<Task>,
    paused: bool,
    revision: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    objective: Option<String>,
    task: String,
    cwd: PathBuf,
    #[serde(default)]
    after: Vec<String>,
    #[serde(default)]
    read_only: bool,
}
#[derive(Serialize, Deserialize)]
struct Task {
    #[serde(flatten)]
    spec: Spec,
    state: String,
    attempts: u8,
    worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ended_ms: Option<u64>,
    evidence: String,
}
fn now_ms() -> Option<u64> {
    std::time::UNIX_EPOCH
        .elapsed()
        .ok()
        .map(|d| d.as_millis() as u64)
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("missing {key}"))
}
fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|x| x.is_ascii_alphanumeric() || b"_-".contains(&x))
}
impl Queue {
    fn new(data: &Value, project: PathBuf) -> Result<Self> {
        let pool = field(data, "pool")?;
        ensure!(
            matches!(
                pool,
                "pool/local-worker" | "pool/local-worker-speed" | "pool/local-worker-intelligence"
            ),
            "expected resolved worker pool"
        );
        let slots = data["slots"].as_u64().context("missing capacity")? as usize;
        let specs: Vec<Spec> = serde_json::from_value(data["tasks"].clone())?;
        ensure!(slots > 0 && !specs.is_empty(), "empty swarm");
        let mut tasks = vec![];
        let mut ids = HashSet::new();
        for mut spec in specs {
            ensure!(
                spec.after.iter().all(|id| ids.contains(id)),
                "list prerequisites before dependents"
            );
            ensure!(
                valid(&spec.id) && ids.insert(spec.id.clone()) && !spec.task.trim().is_empty(),
                "invalid or duplicate task"
            );
            if spec.cwd.is_relative() {
                spec.cwd = project.join(spec.cwd);
            }
            spec.cwd = spec.cwd.canonicalize().context("missing task directory")?;
            ensure!(spec.cwd.is_dir(), "expected task directory");
            tasks.push(Task {
                spec,
                state: "queued".into(),
                attempts: 0,
                worker: None,
                started_ms: None,
                ended_ms: None,
                evidence: String::new(),
            });
        }
        Ok(Self {
            project,
            pool: pool.into(),
            slots,
            tasks,
            paused: false,
            revision: 0,
        })
    }
    fn ready(&self) -> Vec<String> {
        let live: Vec<_> = self
            .tasks
            .iter()
            .filter(|t| matches!(t.state.as_str(), "running" | "launching"))
            .collect();
        if self.paused || live.len() >= self.slots {
            return vec![];
        }
        self.tasks
            .iter()
            .filter(|t| {
                t.state == "queued"
                    && !live.iter().any(|w| {
                        (w.spec.cwd.starts_with(&t.spec.cwd) || t.spec.cwd.starts_with(&w.spec.cwd))
                            && !(w.spec.read_only && t.spec.read_only)
                    })
                    && t.spec.after.iter().all(|id| {
                        self.tasks
                            .iter()
                            .any(|a| a.spec.id == *id && a.state == "verified")
                    })
            })
            .map(|t| t.spec.id.clone())
            .collect()
    }
    fn update(&mut self, action: &str, data: &Value) -> Result<()> {
        match action {
            "pause" => self.paused = true,
            "resume" => self.paused = false,
            "ended" => {
                let worker = field(data, "worker")?;
                let Some(task) = self
                    .tasks
                    .iter_mut()
                    .find(|t| t.state == "running" && t.worker.as_deref() == Some(worker))
                else {
                    return Ok(());
                };
                task.ended_ms = now_ms();
                task.state = if data["success"] == true {
                    "review"
                } else {
                    "failed"
                }
                .into();
            }
            _ => {
                let id = field(data, "id")?;
                if action == "claim" {
                    ensure!(self.ready().iter().any(|x| x == id), "not runnable");
                }
                if action == "started" {
                    let worker = field(data, "worker")?;
                    ensure!(
                        !self
                            .tasks
                            .iter()
                            .any(|t| t.worker.as_deref() == Some(worker)),
                        "worker already assigned"
                    );
                }
                let t = self
                    .tasks
                    .iter_mut()
                    .find(|t| t.spec.id == id)
                    .context("unknown task")?;
                match action {
                    "claim" => {
                        t.state = "launching".into();
                        t.attempts += 1;
                    }
                    "started" if t.state == "launching" => {
                        t.worker = Some(field(data, "worker")?.into());
                        t.started_ms = now_ms();
                        t.state = "running".into();
                    }
                    "unclaimed" if t.state == "launching" => {
                        t.evidence = field(data, "evidence")?.into();
                        t.state = "failed".into();
                    }
                    "block"
                        if !matches!(t.state.as_str(), "launching" | "running" | "verified") =>
                    {
                        t.evidence = field(data, "evidence")?.into();
                        t.state = "blocked".into();
                    }
                    "verify" | "retry"
                        if matches!(t.state.as_str(), "review" | "failed" | "blocked") =>
                    {
                        t.evidence = field(data, "evidence")?.into();
                        if action == "verify" {
                            t.state = "verified".into();
                        } else {
                            ensure!(t.attempts < 2, "retry budget exhausted");
                            if let Some(brief) =
                                data["task"].as_str().filter(|x| !x.trim().is_empty())
                            {
                                t.spec.task = brief.into();
                            }
                            t.worker = None;
                            t.started_ms = None;
                            t.ended_ms = None;
                            t.state = "queued".into();
                        }
                    }
                    _ => bail!("invalid transition from {}", t.state),
                }
            }
        }
        self.revision += 1;
        Ok(())
    }
}
impl Args {
    pub fn run(&self) -> Result<Value> {
        ensure!(valid(&self.run), "invalid run identifier");
        let dir = crate::proc::home_dir().join(".cuttle/swarm");
        let path = dir.join(format!("{}.json", self.run));
        let project = std::env::current_dir()?.canonicalize()?;
        let action = self.action.as_str();
        let read = matches!(action, "status" | "inspect");
        let data = if read || matches!(action, "pause" | "resume") {
            Value::Null
        } else {
            serde_json::from_reader(std::io::stdin().lock())?
        };
        if action == "start" {
            fs::create_dir_all(&dir)?;
            ensure!(
                !dir.is_symlink() && !path.is_symlink(),
                "invalid queue path"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        let _guard = if read {
            None
        } else {
            Some(crate::cluster_edit::EditLock::acquire(&path)?)
        };
        let mut q = if action == "start" {
            ensure!(
                !path.try_exists()?,
                "run exists, inspect it before resuming"
            );
            Queue::new(&data, project.clone())?
        } else {
            serde_json::from_slice::<Queue>(&fs::read(&path)?)?
        };
        ensure!(q.project == project, "wrong project for this run");
        if !read {
            if action != "start" {
                q.update(action, &data)?;
            }
            crate::router::telemetry::write_atomic(&path, &serde_json::to_vec(&q)?)?;
        }
        let tasks = q
            .tasks
            .iter()
            .map(|t| {
                json!({
                    "id": t.spec.id, "state": t.state, "attempts": t.attempts, "worker": t.worker
                })
            })
            .collect::<Vec<_>>();
        let mut output = json!({
            "run": self.run, "pool": q.pool, "revision": q.revision, "paused": q.paused,
            "slots": q.slots, "ready": q.ready(), "tasks": tasks,
            "complete": q.tasks.iter().all(|t| t.state == "verified")
        });
        if action == "inspect" {
            output["tasks"] = serde_json::to_value(q.tasks)?;
        }
        Ok(output)
    }
}
