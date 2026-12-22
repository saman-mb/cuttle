//! Session-owned worker ledger. Cuttle schedules work. Clients launch native workers and verify the actual diff.
mod advice;
mod scope;
use anyhow::{bail, ensure, Context, Result};
use scope::Baseline;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::PathBuf,
};

#[derive(Debug, Clone, clap::Args)]
pub struct Args {
    #[arg(value_parser=["advise","history","accept","start","reprofile","dispatch","claim","started","unclaimed","ended","retry","verify","block","pause","resume","inspect","status"])]
    action: String,
    /// Stable session identifier. Supply action data as JSON on stdin.
    #[arg(long, default_value = "")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    integration: Option<String>,
    // Sequential edits can share a target. Only its last review remains current.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reviews: BTreeMap<PathBuf, Review>,
}
#[derive(Serialize, Deserialize)]
struct Review {
    id: String,
    digest: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    objective: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<PathBuf>,
    task: String,
    cwd: PathBuf,
    #[serde(default)]
    after: Vec<String>,
    #[serde(default)]
    read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check: Option<Check>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    escalate_to: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Check {
    Answer { equals: String },
    File { file: PathBuf, sha256: String },
}
impl Spec {
    fn validate(&self, pool: &str) -> Result<()> {
        let micro = pool == crate::modes::SWARM_POOL;
        match self.kind.as_deref() {
            Some("extract" | "audit" | "review") => {
                ensure!(self.read_only, "inspection tasks must be read_only")
            }
            Some("edit" | "test" | "implement") => {
                ensure!(!self.read_only, "write task cannot be read_only")
            }
            None if !micro => (),
            _ => bail!("expected a supported task kind"),
        }
        if micro {
            ensure!(
                matches!(
                    self.kind.as_deref(),
                    Some("extract" | "audit" | "edit" | "test")
                ),
                "use a general pool for open-ended work"
            );
        }
        if !self.read_only
            && (micro || self.target.is_some() || matches!(self.check, Some(Check::File { .. })))
        {
            let checked = match &self.check {
                Some(Check::File { file, .. }) => Some(file),
                _ => None,
            };
            let target = self.target.as_ref().or(checked)
                .context("Swarm edits and tests need one relative target file. Keep open-ended work with the coordinator")?;
            ensure!(
                target.file_name().is_some()
                    && target
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                    && !target
                        .to_string_lossy()
                        .contains(['*', '?', '\n', '\r', '\0'])
                    && !target.starts_with(".git")
                    && !target.starts_with(".cuttle/swarm")
                    && checked.is_none_or(|file| file == target),
                "expected one relative target file matching the independent check"
            );
        }
        if let Some(next) = &self.escalate_to {
            ensure!(
                self.check.is_some()
                    && matches!(
                        next.as_str(),
                        "pool/local-worker-intelligence" | "pool/local-worker-speed"
                    )
                    && (micro
                        || (pool == "pool/local-worker-speed" && next.ends_with("-intelligence"))),
                "invalid escalation pool"
            );
        }
        match &self.check {
            Some(Check::Answer { equals }) => ensure!(
                self.read_only && !equals.trim().is_empty(),
                "exact answers require a read-only task"
            ),
            Some(Check::File { file, sha256 }) => ensure!(
                !self.read_only
                    && !file.as_os_str().is_empty()
                    && file
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                    && sha256.len() == 64
                    && sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid file check"
            ),
            None => (),
        }
        Ok(())
    }
}
impl Check {
    fn failure(&self) -> &'static str {
        match self {
            Self::Answer { .. } => "independent check failed",
            Self::File { .. } => "independent check failed. Compare the file and trusted reference against the original request. If the reference is wrong, preserve correct work and block the task. Do not rewrite files to satisfy a bad digest.",
        }
    }

    fn passed(&self, cwd: &std::path::Path, output: Option<&str>) -> bool {
        match self {
            Self::Answer { equals } => output.is_some_and(|s| s.trim() == equals.trim()),
            Self::File { file, sha256 } => {
                use sha2::{Digest, Sha256};
                // Never follow a worker-controlled symlink out of its assigned directory.
                let Ok(path) = cwd.join(file).canonicalize() else {
                    return false;
                };
                if path != cwd.join(file) || !path.starts_with(cwd) || !path.is_file() {
                    return false;
                }
                let Ok(mut f) = fs::File::open(path) else {
                    return false;
                };
                let mut hash = Sha256::new();
                std::io::copy(&mut f, &mut hash).is_ok()
                    && hex::encode(hash.finalize()).eq_ignore_ascii_case(sha256)
            }
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Task {
    #[serde(flatten)]
    spec: Spec,
    state: String,
    attempts: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_pool: Option<String>,
    // Two attempts maximum. Retain the original owner across retries and client reloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_worker: Option<String>,
    worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ended_ms: Option<u64>,
    evidence: String,
    #[serde(default)]
    guard_stops: u8,
    #[serde(default)]
    rescued: bool,
    // A failed/blocked attempt accepted on review may need no coordinator edit.
    #[serde(default)]
    recovered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline: Option<Baseline>,
    // Record the target fingerprint before the coordinator can make repairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handoff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt_id: Option<String>,
}
fn now_ms() -> Option<u64> {
    std::time::UNIX_EPOCH
        .elapsed()
        .ok()
        .map(|d| d.as_millis() as u64)
}

impl Task {
    fn first_pass(&self) -> bool {
        self.state == "verified" && self.attempts == 1 && self.guard_stops == 0 && !self.rescued && !self.recovered
    }

    fn pool<'a>(&'a self, default: &'a str) -> &'a str {
        if self.attempts >= 2 || (self.attempts == 1 && self.state == "queued") {
            self.spec.escalate_to.as_deref().unwrap_or(default)
        } else {
            default
        }
    }

    fn requeue(&mut self) {
        self.previous_worker = self.worker.take();
        self.started_ms = None;
        self.ended_ms = None;
        self.state = "queued".into();
        self.handoff = None;
    }

    fn snapshot(&self) -> Option<Baseline> {
        Baseline::capture(&self.spec.cwd, self.spec.target.as_ref()?).ok()
    }
    fn record_review(
        &self,
        reviews: &mut BTreeMap<PathBuf, Review>,
        digest: Option<&str>,
    ) -> Result<()> {
        if let Some(target) = &self.spec.target {
            let digest = match digest {
                Some(value) => value.to_owned(),
                None => Baseline::current_target(&self.spec.cwd, target)?,
            };
            reviews.insert(
                self.spec.cwd.join(target),
                Review { id: self.spec.id.clone(), digest },
            );
        }
        Ok(())
    }
    fn review_changed(&self, reviews: &BTreeMap<PathBuf, Review>) -> bool {
        let Some(target) = &self.spec.target else {
            return false;
        };
        let Some(review) = reviews.get(&self.spec.cwd.join(target)) else {
            // Incomplete ledgers from earlier versions lack review fingerprints.
            return true;
        };
        review.id == self.spec.id
            && Baseline::current_target(&self.spec.cwd, target).ok().as_ref() != Some(&review.digest)
    }
    fn clean(&self) -> bool {
        self.spec.target.is_none()
            || self
                .baseline
                .as_ref()
                .is_some_and(|b| self.snapshot().as_ref() == Some(b))
    }
    fn scope_ok(&self, current: Option<&Baseline>) -> bool {
        self.spec.target.is_none()
            || self.baseline.as_ref().zip(current).is_some_and(|(b, new)| b.same_scope(new))
    }
    // A later writer would invalidate the baseline needed for review or retry.
    // Keep the workspace reserved without occupying a running worker slot.
    fn holds_scope(&self) -> bool {
        self.spec.target.is_some() && matches!(self.state.as_str(), "review" | "failed")
    }

    fn conflicts(&self, other: &Task) -> bool {
        !(self.spec.read_only && other.spec.read_only)
            && (self.spec.cwd.starts_with(&other.spec.cwd)
                || other.spec.cwd.starts_with(&self.spec.cwd))
    }

    fn finish(&mut self, data: &Value) {
        let success = data["success"] == true;
        self.state = if success { "review" } else { "failed" }.into();
        let current = self.snapshot();
        self.handoff = current.as_ref().map(|s| s.target.clone());
        if let Some(reason @ ("tool_loop" | "context_limit")) = data["guard"].as_str() {
            self.guard_stops += 1;
            // A bounded editor may have completed the exact requested change
            // before repeating an edit. Keep the stop visible and only credit
            // a changed, independently checked file with an intact workspace.
            if reason == "tool_loop"
                && data["runtime_failure"] != true
                && data["reconciled"] != true
                && self.spec.kind.as_deref() == Some("edit")
                && matches!(&self.spec.check, Some(check @ Check::File { .. }) if check.passed(&self.spec.cwd, None))
                && self.baseline.as_ref().is_some_and(|old| {
                    current.as_ref().is_some_and(|new| old != new && old.same_scope(new))
                })
            {
                self.state = "verified".into();
                self.recovered = true;
                self.evidence = "independent file and scope checks passed after tool loop stop".into();
                return;
            }
            self.evidence =
                format!("worker stopped by guard ({reason}), inspect changes before retry");
            self.state = "failed".into();
            return;
        }
        if !self.scope_ok(current.as_ref()) {
            self.state = "failed".into();
            self.evidence = "Workspace changed outside the target or scope could not be established. Inspect before recovery.".into();
            return;
        }
        let Some(check) = &self.spec.check else {
            return;
        };
        if data["runtime_failure"] == true || data["reconciled"] == true {
            return;
        }
        if success && check.passed(&self.spec.cwd, data["output"].as_str()) {
            self.state = "verified".into();
            self.evidence = "independent check passed".into();
        } else {
            self.evidence = if success {
                check.failure()
            } else {
                "worker failed"
            }
            .into();
            if self.attempts < 2 && self.clean() {
                self.requeue();
            } else {
                self.state = "failed".into();
            }
        }
    }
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
    fn metrics(&self) -> Value {
        json!({
            "guard_stops":self.tasks.iter().map(|t|u64::from(t.guard_stops)).sum::<u64>(),
            "rescued":self.tasks.iter().filter(|t|t.rescued).count(),
            "recovered":self.tasks.iter().filter(|t|t.recovered).count(),
            "first_pass":self.tasks.iter().filter(|t| t.first_pass()).count(),
            "verified":self.tasks.iter().filter(|t|t.state=="verified").count(),
            "retries":self.tasks.iter().filter(|t|t.attempts>1).count(),
            "failed":self.tasks.iter().filter(|t|t.state=="failed").count()
        })
    }
    // #136: reconcile in-flight tasks only when the caller supplies an
    // explicit live worker map; a task whose owner (current or previous
    // worker) is absent from that map fails with reconciliation evidence,
    // and the bounded `retry` action still requeues within budget. An
    // absent map is silence, not liveness: plain CLI calls between worker
    // start and end never touch in-flight tasks; a restarted coordinator
    // passes its authoritative set — possibly empty — to reap.
    fn reconcile(&mut self, live: Option<&HashSet<String>>) {
        let Some(live) = live else { return };
        let mut changed = false;
        for t in &mut self.tasks {
            if !matches!(t.state.as_str(), "running" | "launching") {
                continue;
            }
            if t.worker.is_none() {
                continue;
            } // missing launch receipts require reconciliation
            let alive = t
                .worker
                .iter()
                .chain(t.previous_worker.iter())
                .any(|w| live.contains(w));
            if alive {
                continue;
            }
            t.state = "failed".into();
            t.evidence = "reconciled: worker not live".into();
            changed = true;
        }
        if changed {
            self.revision += 1;
        }
    }

    fn new(data: &Value, project: PathBuf) -> Result<Self> {
        let pool = field(data, "pool")?;
        ensure!(
            crate::modes::worker_pool_id(pool),
            "expected resolved worker pool"
        );
        let slots = data["slots"].as_u64().context("missing capacity")? as usize;
        let mut entries = data["tasks"].clone();
        if let Some(defaults) = data.get("defaults") {
            let defaults = defaults.as_object().context("expected shared task fields")?;
            for (key, value) in defaults {
                ensure!(
                    matches!(key.as_str(), "task" | "kind" | "target")
                        && value.as_str().is_some_and(|s| !s.trim().is_empty()),
                    "defaults may only contain a nonempty task, kind or target"
                );
            }
            for entry in entries.as_array_mut().context("expected a task list")? {
                let fields = entry.as_object_mut().context("expected a task object")?;
                for (key, value) in defaults {
                    let selected = fields.entry(key).or_insert_with(|| value.clone());
                    ensure!(selected.is_string(), "invalid override for {key}");
                }
            }
        }
        let specs: Vec<Spec> = serde_json::from_value(entries)?;
        ensure!(slots > 0 && !specs.is_empty(), "empty swarm");
        let mut tasks = vec![];
        let mut ids = HashSet::new();
        for mut spec in specs {
            spec.validate(pool)?;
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
            if !spec.read_only
                && (spec.target.is_some() || matches!(spec.check, Some(Check::File { .. })))
            {
                if let Some(Check::File { file, .. }) = &spec.check {
                    spec.target = Some(file.clone());
                }
                let target = spec
                    .cwd
                    .join(spec.target.as_ref().context("missing target")?);
                let parent = target
                    .parent()
                    .context("missing parent")?
                    .canonicalize()
                    .context("target directory must already exist")?;
                ensure!(
                    parent.is_dir()
                        && parent.starts_with(&spec.cwd)
                        && target.parent() == Some(parent.as_path()),
                    "target outside work directory"
                );
                ensure!(!target.is_symlink(), "target must not be a symlink");
                if spec.kind.as_deref() == Some("edit") || target.try_exists()? {
                    ensure!(
                        target.is_file(),
                        "expected an existing file for this change"
                    );
                }
            }
            tasks.push(Task {
                spec,
                state: "queued".into(),
                attempts: 0,
                previous_pool: None,
                previous_worker: None,
                worker: None,
                started_ms: None,
                ended_ms: None,
                evidence: String::new(),
                guard_stops: 0,
                rescued: false,
                recovered: false,
                baseline: None,
                handoff: None,
                model: None,
                attempt_id: None,
            });
        }
        Ok(Self {
            project,
            pool: pool.into(),
            slots,
            tasks,
            paused: false,
            revision: 0,
            integration: None,
            reviews: BTreeMap::new(),
        })
    }
    fn ready(&self) -> Vec<String> {
        self.candidates(true).0
    }

    // The advertised batch must fit together. A single reservation can also
    // select a later eligible task if an earlier task's pool is unavailable.
    // The second value distinguishes idle slots caused by workspace overlap
    // from dependencies, exhausted capacity or a paused queue.
    fn candidates(&self, batch: bool) -> (Vec<String>, bool) {
        let mut live = 0;
        let mut reserved = Vec::new();
        for task in &self.tasks {
            let running = matches!(task.state.as_str(), "running" | "launching");
            if running {
                live += 1;
            }
            if running || task.holds_scope() {
                reserved.push(task);
            }
        }
        if self.paused || live >= self.slots {
            return (vec![], false);
        }
        let free = self.slots - live;
        let mut overlap = false;
        let mut selected: Vec<&Task> = Vec::new();
        for t in &self.tasks {
            if t.state != "queued"
                || !t.spec.after.iter().all(|id| {
                    self.tasks
                        .iter()
                        .any(|a| a.spec.id == *id && a.state == "verified")
                })
            {
                continue;
            }
            if reserved.iter().any(|w| t.conflicts(w))
                || (batch && selected.iter().any(|w| t.conflicts(w)))
            {
                overlap = true;
                continue;
            }
            selected.push(t);
            if batch && selected.len() == free {
                break;
            }
        }
        let limited = overlap && selected.len() < free;
        (selected.iter().map(|t| t.spec.id.clone()).collect(), limited)
    }
    // Select and reserve one launch under the ledger lock. Never expose the verifier.
    fn dispatch(&mut self, capacity: &Value) -> Result<(Value, &'static str)> {
        let (ready, _) = self.candidates(false);
        let live: Vec<_> = self
            .tasks
            .iter()
            .filter(|t| matches!(t.state.as_str(), "running" | "launching"))
            .collect();
        let limit = |pool: &str| capacity[pool].as_u64().map(|v| v as usize);
        let mut reason = "busy";
        for id in ready {
            let task = self.tasks.iter().find(|t| t.spec.id == id).unwrap();
            let pool = task.pool(&self.pool);
            match limit(pool) {
                None => {
                    reason = "unknown";
                    continue;
                }
                Some(0) => {
                    reason = "unavailable";
                    continue;
                }
                Some(n) if live.iter().filter(|t| t.pool(&self.pool) == pool).count() >= n => {
                    continue
                }
                _ => {}
            }
            let mut brief = task.spec.task.clone();
            if !task.spec.read_only {
                if let Some(target) = &task.spec.target {
                    brief = format!("Only writable file: {}. {brief}", json!(target));
                }
            }
            let mut launch = json!({
                "id": id, "pool": pool, "cwd": task.spec.cwd, "task": brief,
                "kind": task.spec.kind, "read_only": task.spec.read_only,
                "independent_review": task.spec.check.is_some() || pool == crate::modes::SWARM_POOL
            });
            self.update("claim", &launch)?;
            launch["attempt_id"] = json!(
                self.tasks
                    .iter()
                    .find(|t| t.spec.id == id)
                    .unwrap()
                    .attempt_id
            );
            return Ok((launch, "available"));
        }
        if reason != "busy" {
            self.update("pause", &Value::Null)?;
        }
        Ok((Value::Null, reason))
    }

    // Batch reviews while independent work can still make progress. Wake early
    // for a prerequisite so a long-running sibling cannot stall the next step.
    fn pending_review(&self) -> Option<&Task> {
        let first = self.tasks.iter().find(|t| t.state == "review")?;
        if !self.tasks.iter().any(|t| matches!(t.state.as_str(), "running" | "launching"))
            && self.ready().is_empty()
        {
            return Some(first);
        }
        self.tasks.iter().find(|t| {
            t.state == "review" && self.tasks.iter().any(|next| {
                next.state == "queued"
                    && (next.spec.after.contains(&t.spec.id) || (t.holds_scope() && t.conflicts(next)))
            })
        })
    }

    fn notice(&self, worker: &str) -> Value {
        let Some(t) = self
            .tasks
            .iter()
            .find(|t| t.worker.as_deref() == Some(worker))
        else {
            return Value::Null;
        };
        match t.state.as_str() {
            "failed" => json!({"kind":"failed","id":t.spec.id,"exhausted":t.attempts >= 2}),
            _ => self.pending_review().map_or(Value::Null, |review| {
                json!({"kind":"review","id":review.spec.id})
            }),
        }
    }

    fn update(&mut self, action: &str, data: &Value) -> Result<()> {
        match action {
            "accept" => {
                ensure!(
                    self.tasks.iter().all(|t| t.state == "verified"),
                    "unverified tasks remain"
                );
                let stale: Vec<_> = self.tasks.iter()
                    .filter(|t| t.review_changed(&self.reviews))
                    .map(|t| t.spec.id.as_str())
                    .collect();
                ensure!(
                    stale.is_empty(),
                    "Changed or missing review targets for {}. Check these files and verify the affected IDs again before accept",
                    stale.join(", ")
                );
                self.integration = Some(field(data, "evidence")?.to_owned());
            }
            "pause" => self.paused = true,
            "resume" => self.paused = false,
            "reprofile" => {
                let pool = field(data, "pool")?;
                ensure!(
                    matches!(
                        pool,
                        "pool/local-worker-speed" | "pool/local-worker-intelligence"
                    ),
                    "expected Speed or Intelligence worker pool"
                );
                let slots = data["slots"].as_u64().context("missing capacity")?;
                ensure!(slots > 0, "no live capacity");
                ensure!(
                    self.tasks
                        .iter()
                        .all(|t| !matches!(t.state.as_str(), "running" | "launching")),
                    "cannot change profiles with active workers"
                );
                for task in &mut self.tasks {
                    if task.state != "verified" {
                        task.spec.validate(pool)?;
                    }
                    if task.attempts > 0 && task.previous_pool.is_none() {
                        task.previous_pool = Some(task.pool(&self.pool).to_owned());
                    }
                }
                self.pool = pool.to_owned();
                self.slots = usize::try_from(slots)?;
            }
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
                task.model = data["model"]
                    .as_str()
                    .filter(|v| {
                        !v.is_empty()
                            && v.len() <= 256
                            && v.bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"._/:@+-".contains(&c))
                    })
                    .map(str::to_owned);
                task.finish(data);
                if task.state == "verified" {
                    task.record_review(&mut self.reviews, task.handoff.as_deref())?;
                }
                if data["runtime_failure"] == true {
                    self.paused = true;
                } else if !self.paused
                    && self.pool == crate::modes::SWARM_POOL
                    && task.state == "failed"
                    && task.spec.read_only
                    && task.attempts == 1
                    && (task.guard_stops > 0
                        || (task.spec.check.is_none() && data["confirmed"] == true))
                {
                    task.evidence = "Confirmed read-only failure. One bounded retry.".into();
                    task.spec.task.push_str("\nRecovery: narrow reads to the requested evidence. Avoid repeated queries. Return findings or a concrete blocker within eight tool calls.");
                    task.requeue();
                }
            }
            _ => {
                let id = field(data, "id")?;
                if action == "claim" {
                    ensure!(
                        self.candidates(false).0.iter().any(|x| x == id),
                        "not runnable"
                    );
                }
                if action == "started" {
                    let worker = field(data, "worker")?;
                    // #136: identity is preserved informationally across
                    // requeue (previous_worker), but a stale identity never
                    // re-authorizes a direct claim — revival flows through
                    // ended -> retry -> claim like every bounded recovery.
                    ensure!(
                        !self
                            .tasks
                            .iter()
                            .any(|t| t.worker.as_deref() == Some(worker)
                                || t.previous_worker.as_deref() == Some(worker)),
                        "worker already assigned"
                    );
                }
                let index = self
                    .tasks
                    .iter()
                    .position(|t| t.spec.id == id)
                    .context("unknown task")?;
                let prior = &self.tasks[index];
                let recheck = action == "verify" && prior.state == "verified"
                    && self.integration.is_none() && prior.review_changed(&self.reviews);
                if recheck {
                    ensure!(
                        !self.tasks.iter().any(|other| prior.conflicts(other)
                            && (other.holds_scope() || matches!(other.state.as_str(), "launching" | "running"))),
                        "another task still owns this workspace"
                    );
                }
                let t = &mut self.tasks[index];
                if matches!(action, "started" | "unclaimed") {
                    if let Some(attempt) = data.get("attempt_id") {
                        ensure!(
                            attempt.as_str() == t.attempt_id.as_deref() && attempt.is_string(),
                            "stale launch receipt"
                        );
                    }
                }
                match action {
                    "claim" => {
                        t.baseline = t.snapshot();
                        t.attempt_id = Some(format!(
                            "{}-{}-{:016x}",
                            t.spec.id,
                            t.attempts + 1,
                            rand::random::<u64>()
                        ));
                        t.state = "launching".into();
                        t.previous_pool = None;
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
                        if matches!(t.state.as_str(), "review" | "failed" | "blocked") || recheck =>
                    {
                        t.evidence = field(data, "evidence")?.into();
                        if action == "verify" {
                            // Never mark verified without evidence, whatever
                            // the transport did to the payload.
                            ensure!(
                                !t.evidence.trim().is_empty(),
                                "verify requires non-empty evidence"
                            );
                            if let Some(check) = &t.spec.check {
                                ensure!(
                                    check.passed(&t.spec.cwd, data["output"].as_str()),
                                    "{}", check.failure()
                                );
                            }
                            if let Some(target) = &t.spec.target {
                                let path = t.spec.cwd.join(target);
                                ensure!(
                                    path.is_file() && path.canonicalize()? == path,
                                    "expected the original regular target file"
                                );
                            }
                            let current = t.snapshot();
                            ensure!(
                                t.scope_ok(current.as_ref())
                                    || (t.baseline.is_none() && data["scope_reviewed"] == true),
                                "verify the complete workspace scope before accepting this change"
                            );
                            if t.spec.target.is_some() {
                                t.record_review(
                                    &mut self.reviews,
                                    current.as_ref().map(|s| s.target.as_str()),
                                )?;
                                match (&t.handoff, current) {
                                    (Some(before), Some(after)) => t.rescued |= before != &after.target,
                                    // Older receipts have no evidence of the worker's final file.
                                    _ => t.recovered = true,
                                }
                            }
                            t.rescued |= data["rescued"] == true;
                            t.recovered |= matches!(t.state.as_str(), "failed" | "blocked");
                            t.state = "verified".into();
                        } else {
                            ensure!(t.attempts < 2, "retry budget exhausted");
                            ensure!(t.clean() || (t.baseline.is_none() && data["scope_reviewed"] == true), "preserve partial changes and restore a clean baseline before retry");
                            t.rescued |= data["rescued"] == true;
                            if let Some(brief) =
                                data["task"].as_str().filter(|x| !x.trim().is_empty())
                            {
                                t.spec.task = brief.into();
                            }
                            t.requeue();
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
        let dir = crate::proc::home_dir().join(".cuttle/swarm");
        let path = dir.join(format!("{}.json", self.run));
        let project = std::env::current_dir()?.canonicalize()?;
        let action = self.action.as_str();
        if matches!(action, "advise" | "history") {
            let runs = advice::history(&dir, &project)?;
            if action == "history" {
                return Ok(json!({"runs":runs}));
            }
            let input: Value = serde_json::from_reader(std::io::stdin().lock())?;
            return advice::advise(&Queue::new(&input, project)?, &input, &runs);
        }
        ensure!(valid(&self.run), "invalid run identifier");
        ensure!(
            !dir.is_symlink() && !path.is_symlink(),
            "invalid queue path"
        );
        let read = matches!(action, "status" | "inspect");
        let data = if read || matches!(action, "pause" | "resume") {
            Value::Null
        } else {
            serde_json::from_reader(std::io::stdin().lock())?
        };
        // Re-evaluate the actual batch before any lock, ledger or reservation.
        // A previous recommendation is not authorization for a changed batch.
        let start = if action == "start" {
            let q = Queue::new(&data, project.clone())?;
            if data["force_delegate"] != true {
                let runs = advice::history(&dir, &project)?;
                let decision = advice::advise(&q, &data, &runs)?;
                if decision["should_delegate"] != true {
                    return Ok(decision);
                }
            }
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
            Some(q)
        } else {
            None
        };
        let _guard = if read {
            None
        } else {
            Some(crate::cluster_edit::EditLock::acquire(&path)?)
        };
        let mut q = if let Some(q) = start {
            ensure!(
                !path.try_exists()?,
                "run exists, inspect it before resuming"
            );
            q
        } else {
            serde_json::from_slice::<Queue>(&fs::read(&path)?)?
        };
        ensure!(q.project == project, "wrong project for this run");
        let before = q.revision;
        let paused = q.paused;
        let mut launch = Value::Null;
        let mut notice = Value::Null;
        let mut capacity_state = "unchecked";
        if !read {
            // #136: reconcile only when the caller supplies an explicit live
            // worker map. An absent map means the caller has no live-worker
            // knowledge (plain CLI calls); a restarted coordinator passes its
            // authoritative set, possibly empty, to reap not-live tasks.
            let live_workers = data
                .get("live_workers")
                .map(|ids| {
                    ids.as_array()
                        .context("expected a live worker list")?
                        .iter()
                        .map(|id| {
                            id.as_str()
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_owned)
                                .context("invalid live worker ID")
                        })
                        .collect::<Result<HashSet<_>>>()
                })
                .transpose()?;
            q.reconcile(live_workers.as_ref());
            match action {
                "start" => (),
                "dispatch" => (launch, capacity_state) = q.dispatch(&data["capacity"])?,
                "verify" if data.get("results").is_some() => {
                    // Apply each usual check under one lock. Nothing is written
                    // until all rows pass, including a duplicate-ID check.
                    ensure!(data.as_object().is_some_and(|m| m.len() == 1), "supply only results");
                    let rows = data["results"].as_array().context("expected verification results")?;
                    ensure!(!rows.is_empty() && rows.len() <= q.tasks.len(), "invalid verification count");
                    let mut seen = HashSet::new();
                    for row in rows {
                        let id = field(row, "id")?;
                        ensure!(seen.insert(id), "duplicate verification for {id}");
                        ensure!(row.get("results").is_none(), "nested results are invalid");
                        q.update("verify", row).with_context(|| format!("verify {id}"))?;
                    }
                }
                _ => q.update(action, &data)?,
            }
            if action == "start" || before != q.revision {
                crate::router::telemetry::write_atomic(&path, &serde_json::to_vec(&q)?)?;
                if !paused && q.paused && (action == "dispatch" || data["unavailable"] == true) {
                    notice = json!({"kind":"paused","reason":if action == "dispatch" {
                        if capacity_state == "unknown" {"Capacity could not be read. Check client access."} else {"Worker capacity is unavailable."}
                    } else {
                        "Worker gateway unavailable."
                    }});
                } else if action == "ended" && !q.paused {
                    notice = q.notice(field(&data, "worker")?);
                }
            }
        }
        let tasks = q
            .tasks
            .iter()
            .map(|t| {
                let mut item = json!({
                    "id": t.spec.id, "state": t.state, "attempts": t.attempts, "worker": t.worker
                });
                if let Some(owner) = &t.previous_worker {
                    item["previous_worker"] = json!(owner);
                }
                item
            })
            .collect::<Vec<_>>();
        let (ready, workspace_limited) = q.candidates(true);
        let reconcile: Vec<_> = q
            .tasks
            .iter()
            .filter(|t| t.state == "launching")
            .map(|t| &t.spec.id)
            .collect();
        let mut output = json!({
            "dispatchable": ready.len(), "reconcile": reconcile, "capacity_state": capacity_state,
            "workspace_limited": workspace_limited,
            "run": self.run, "pool": q.pool, "revision": q.revision, "paused": q.paused,
            "slots": q.slots, "ready": ready, "tasks": tasks,
            "launch": launch, "notice": notice, "review_due": q.pending_review().is_some(),
            "attention": q.tasks.iter().filter(|t| matches!(t.state.as_str(), "failed" | "review" | "launching"))
                .map(|t| &t.spec.id).collect::<Vec<_>>(),
            "metrics":q.metrics(),
            "integrated":q.integration.is_some(),
            "complete": q.tasks.iter().all(|t| t.state == "verified")
        });
        if action == "inspect" {
            output["integration_evidence"] = json!(q.integration);
            output["tasks"] = serde_json::to_value(&q.tasks)?;
            for (item, t) in output["tasks"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .zip(&q.tasks)
            {
                item["pool"] = json!(match t.state.as_str() {
                    "queued" | "launching" => t.pool(&q.pool),
                    _ => t
                        .previous_pool
                        .as_deref()
                        .unwrap_or_else(|| t.pool(&q.pool)),
                });
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_spec(id: &str, cwd: &std::path::Path) -> Value {
        json!({"id": id, "task": format!("do {id}"), "cwd": cwd})
    }

    fn ledger(dir: &std::path::Path, ids: &[&str]) -> Queue {
        // Distinct directories per task: ready() serializes tasks sharing a
        // work directory against each other.
        let tasks: Vec<_> = ids
            .iter()
            .map(|id| {
                let sub = dir.join(id);
                fs::create_dir_all(&sub).unwrap();
                task_spec(id, &sub)
            })
            .collect();
        Queue::new(
            &json!({"pool": "pool/local-worker-speed", "slots": 4, "tasks": tasks}),
            dir.to_path_buf(),
        )
        .unwrap()
    }

    #[test]
    fn overlapping_writer_waits_for_scope_review_without_blocking_other_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for ok in [true, false] {
            let mut q = ledger(&root, &["a", "b", "c"]);
            let cwd = root.join("a");
            q.tasks[0].spec.target = Some("first".into());
            q.tasks[1].spec.cwd = cwd.clone();
            q.tasks[1].spec.target = Some("second".into());
            fs::write(cwd.join("first"), "before").unwrap();
            q.update("claim", &json!({"id":"a"})).unwrap();
            q.update("started", &json!({"id":"a","worker":"w1"})).unwrap();
            fs::write(cwd.join("first"), "after").unwrap();
            q.update("ended", &json!({"worker":"w1","success":ok})).unwrap();
            assert_eq!(q.ready(), ["c"]);
            assert!(q.update("claim", &json!({"id":"b"})).is_err());
            assert_eq!(q.notice("w1")["kind"], if ok { "review" } else { "failed" });
            q.update("verify", &json!({"id":"a","evidence":"checked file and scope"})).unwrap();
            assert_eq!(q.ready(), ["b","c"]);
        }
    }

    #[test]
    fn verification_after_failure_counts_as_recovery_even_without_a_coordinator_edit() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = ledger(&dir.path().canonicalize().unwrap(), &["a", "b"]);
        for (id, success) in [("a", false), ("b", true)] {
            q.update("claim", &json!({"id":id})).unwrap();
            q.update("started", &json!({"id":id,"worker":id})).unwrap();
            q.update("ended", &json!({"worker":id,"success":success})).unwrap();
            q.update("verify", &json!({"id":id,"evidence":"independent tests passed"})).unwrap();
        }
        let resumed: Queue = serde_json::from_value(serde_json::to_value(&q).unwrap()).unwrap();
        assert_eq!(resumed.metrics()["first_pass"], 1);
        assert_eq!(resumed.metrics()["recovered"], 1);
        assert_eq!(resumed.metrics()["rescued"], 0);
    }

    #[test]
    fn reviews_wait_for_the_batch_unless_they_unlock_other_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = ledger(&dir.path().canonicalize().unwrap(), &["a", "b", "c"]);
        for (id, worker) in [("a", "w1"), ("b", "w2")] {
            q.update("claim", &json!({"id":id})).unwrap();
            q.update("started", &json!({"id":id,"worker":worker})).unwrap();
        }
        q.update("ended", &json!({"worker":"w1","success":true})).unwrap();
        assert!(q.notice("w1").is_null());
        q.tasks[2].spec.after.push("a".into());
        assert_eq!(q.notice("w1")["kind"], "review");
        q.tasks[2].spec.after.clear();
        q.tasks[2].state = "verified".into();
        q.tasks[1].spec.check = Some(Check::Answer { equals: "ok".into() });
        q.update("ended", &json!({"worker":"w2","success":true,"output":"ok"})).unwrap();
        assert_eq!(q.tasks[1].state, "verified");
        assert_eq!(q.notice("w2"), json!({"kind":"review","id":"a"}));
    }

    #[test]
    fn a_guarded_edit_needs_an_independent_exact_change_and_clean_scope() {
        use sha2::{Digest, Sha256};
        for (content, collateral, stopped, initially_ok, accepted) in [
            ("correct", false, false, false, true),
            ("incorrect", false, false, false, false),
            ("correct", true, false, false, false),
            ("correct", false, true, false, false),
            ("correct", false, false, true, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let path = cwd.join("item");
            fs::write(&path, if initially_ok { "correct" } else { "old" }).unwrap();
            let mut q = Queue::new(&json!({
                "pool":"pool/local-worker-speed","slots":1,"tasks":[{
                    "id":"test","task":"edit","kind":"edit","cwd":cwd,
                    "check":{"file":"item","sha256":hex::encode(Sha256::digest(b"correct"))}
                }]
            }), cwd.clone()).unwrap();
            q.update("claim", &json!({"id":"test"})).unwrap();
            q.update("started", &json!({"id":"test","worker":"w"})).unwrap();
            fs::write(path, content).unwrap();
            if collateral {
                fs::write(cwd.join("other"), "unexpected").unwrap();
            }
            q.update("ended", &json!({"worker":"w","guard":"tool_loop","success":false,
                "runtime_failure":stopped})).unwrap();
            assert_eq!(q.tasks[0].state, if accepted { "verified" } else { "failed" });
            assert_eq!(q.metrics()["guard_stops"], 1);
            assert_eq!(q.metrics()["first_pass"], 0);
            assert_eq!(q.paused, stopped);
        }
    }

    #[test]
    fn wrong_reference_preserves_work_and_blocks_verification() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let file = cwd.join("item");
        fs::write(&file, "old").unwrap();
        let mut q = Queue::new(&json!({
            "pool":"pool/local-worker-speed","slots":1,"tasks":[{
                "id":"test","task":"edit","kind":"edit","cwd":cwd,
                "check":{"file":"item","sha256":hex::encode(Sha256::digest(b"bad reference"))}
            }]
        }), cwd).unwrap();
        q.update("claim", &json!({"id":"test"})).unwrap();
        q.update("started", &json!({"id":"test","worker":"w"})).unwrap();
        fs::write(&file, "valid change").unwrap();
        q.update("ended", &json!({"worker":"w","success":true})).unwrap();
        assert_eq!(q.tasks[0].state, "failed");
        assert!(q.tasks[0].evidence.contains("reference"));
        let err = q.update("verify", &json!({"id":"test","evidence":"reviewed",
            "scope_reviewed":true,"rescued":true})).unwrap_err();
        assert!(err.to_string().contains("reference"));
        assert_eq!(q.tasks[0].state, "failed");
        assert!(q.update("accept", &json!({"evidence":"done"})).is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), "valid change");
    }

    // #136 bullet 1: verify is evidence-gated.
    #[test]
    fn swarm_queue_verify_requires_nonempty_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let mut q = ledger(&dir, &["a"]);
        q.update("claim", &json!({"id": "a"})).unwrap();
        q.update("started", &json!({"id": "a", "worker": "w1"}))
            .unwrap();
        q.update("ended", &json!({"worker": "w1", "success": true}))
            .unwrap();
        assert_eq!(q.tasks[0].state, "review");
        let err = q.update("verify", &json!({"id": "a"})).unwrap_err();
        assert!(err.to_string().contains("evidence"), "{err:#}");
        assert_eq!(q.tasks[0].state, "review");
        let err = q
            .update("verify", &json!({"id": "a", "evidence": "   "}))
            .unwrap_err();
        assert!(err.to_string().contains("evidence"), "{err:#}");
        assert_eq!(q.tasks[0].state, "review");
        q.update("verify", &json!({"id": "a", "evidence": "diff inspected"}))
            .unwrap();
        assert_eq!(q.tasks[0].state, "verified");
        assert_eq!(q.tasks[0].evidence, "diff inspected");
    }

    // #136 bullet 2: a live worker map fails tasks whose owner is gone,
    // preserving the bounded retry.
    #[test]
    fn swarm_queue_reconcile_fails_tasks_whose_worker_is_not_live() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let mut q = ledger(&dir, &["a", "b"]);
        for (id, worker) in [("a", "w1"), ("b", "w2")] {
            q.update("claim", &json!({"id": id})).unwrap();
            q.update("started", &json!({"id": id, "worker": worker}))
                .unwrap();
        }
        let live: HashSet<String> = ["w2".to_string()].into_iter().collect();
        q.reconcile(Some(&live));
        assert_eq!(q.tasks[0].state, "failed");
        assert_eq!(q.tasks[0].evidence, "reconciled: worker not live");
        assert_eq!(q.tasks[1].state, "running");
        // The bounded retry path still accepts the reconciled failure.
        q.update("retry", &json!({"id": "a", "evidence": "narrow scope"}))
            .unwrap();
        assert_eq!(q.tasks[0].state, "queued");
        assert_eq!(q.tasks[0].attempts, 1);
    }

    // #136 bullet 3: identity is preserved across requeue (previous_worker)
    // and stays informational — it never re-authorizes a direct claim.
    #[test]
    fn swarm_queue_revived_worker_keeps_identity() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let mut q = ledger(&dir, &["a", "b"]);
        q.update("claim", &json!({"id": "a"})).unwrap();
        q.update("started", &json!({"id": "a", "worker": "w1"}))
            .unwrap();
        q.update("ended", &json!({"worker": "w1", "success": false}))
            .unwrap();
        q.update("retry", &json!({"id": "a", "evidence": "retry"}))
            .unwrap();
        assert_eq!(q.tasks[0].state, "queued");
        assert_eq!(q.tasks[0].previous_worker.as_deref(), Some("w1"));
        // A live-map check still counts the previous owner as known identity.
        let live: HashSet<String> = ["w1".to_string()].into_iter().collect();
        q.reconcile(Some(&live));
        assert_eq!(q.tasks[0].state, "queued");
        // Revival flows through claim -> started like any bounded recovery:
        // the preserved previous identity never re-authorizes a direct
        // re-claim; a fresh worker takes over and the history stays visible.
        q.update("claim", &json!({"id": "a"})).unwrap();
        let err = q
            .update("started", &json!({"id": "a", "worker": "w1"}))
            .unwrap_err();
        assert!(
            err.to_string().contains("worker already assigned"),
            "{err:#}"
        );
        assert_eq!(q.tasks[0].state, "launching");
        assert_eq!(q.tasks[0].previous_worker.as_deref(), Some("w1"));
        q.update("started", &json!({"id": "a", "worker": "w2"}))
            .unwrap();
        assert_eq!(q.tasks[0].state, "running");
        assert_eq!(q.tasks[0].worker.as_deref(), Some("w2"));
        // Another task cannot steal that identity.
        q.update("claim", &json!({"id": "b"})).unwrap();
        let err = q
            .update("started", &json!({"id": "b", "worker": "w1"}))
            .unwrap_err();
        assert!(
            err.to_string().contains("worker already assigned"),
            "{err:#}"
        );
    }

    // #136 bullet 4: reconciliation waits for an explicit live map. A
    // plain CLI call (no live_workers payload) never implies liveness; a
    // restarted coordinator passes its authoritative set — possibly empty —
    // and only then do not-live tasks fail with reconciliation evidence.
    #[test]
    fn swarm_queue_reaper_waits_for_explicit_live_map() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let project = std::env::current_dir().unwrap().canonicalize().unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let task = |id: &str, attempts: u8, state: &str, worker: &str| {
            json!({
                "id": id, "task": format!("do {id}"), "cwd": work,
                "after": [], "read_only": false,
                "state": state, "attempts": attempts, "worker": worker,
                "evidence": "", "guard_stops": 0, "rescued": false,
            })
        };
        let queue = json!({
            "project": project, "pool": "pool/local-worker-speed", "slots": 2,
            "tasks": [task("a", 1, "running", "w1"), task("b", 2, "launching", "w2")],
            "paused": false, "revision": 3,
        });
        let swarm_dir = home.join(".cuttle").join("swarm");
        fs::create_dir_all(&swarm_dir).unwrap();
        let path = swarm_dir.join("restart.json");
        fs::write(&path, serde_json::to_vec(&queue).unwrap()).unwrap();
        let _home = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        // pause is a write action with no stdin payload: no live map, so
        // in-flight tasks must stay exactly as they are.
        let args = Args {
            action: "pause".into(),
            run: "restart".into(),
        };
        args.run().unwrap();
        let reloaded: Queue = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(reloaded.tasks[0].state, "running");
        assert_eq!(reloaded.tasks[0].evidence, "");
        assert_eq!(reloaded.tasks[1].state, "launching");
        assert_eq!(reloaded.tasks[1].evidence, "");
        // A restarted coordinator asserts its live set (here: empty): both
        // not-live tasks fail with evidence, and the bounded retry path
        // still requeues within budget while recognizing the prior worker.
        let mut q = reloaded;
        q.reconcile(Some(&HashSet::new()));
        assert_eq!(q.tasks[0].state, "failed");
        assert_eq!(q.tasks[0].evidence, "reconciled: worker not live");
        assert_eq!(q.tasks[1].state, "failed");
        assert_eq!(q.tasks[1].evidence, "reconciled: worker not live");
        q.update(
            "retry",
            &json!({ "id": "a", "evidence": "coordinator retry after restart reconcile" }),
        )
        .unwrap();
        assert_eq!(q.tasks[0].state, "queued");
        assert_eq!(q.tasks[0].previous_worker.as_deref(), Some("w1"));
        assert_eq!(q.tasks[1].state, "failed");
        std::env::set_var("HOME", _home.unwrap_or_default());
    }
}
