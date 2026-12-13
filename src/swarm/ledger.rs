use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus {
    Queued,
    Claimed,
    Verifying,
    Reviewing,
    Merged,
    Escalated,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRound {
    pub round: u32,
    pub verdict: String,
    pub score: u32,
    pub defects: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    pub title: String,
    pub brief_path: String,
    pub owned_files: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub verify_cmd: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_queued")]
    pub status: TicketStatus,
    #[serde(default)]
    pub assigned_slot: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub handoff_commit: Option<String>,
    #[serde(default)]
    pub author_model: Option<String>,
    #[serde(default)]
    pub author_family: Option<String>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(default)]
    pub review_rounds: Vec<ReviewRound>,
    #[serde(default)]
    pub last_error: Option<String>,
}

fn default_queued() -> TicketStatus {
    TicketStatus::Queued
}

fn default_max_attempts() -> u32 {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEvent {
    pub at: String,
    pub ticket_id: Option<String>,
    pub event: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmLedger {
    pub schema_version: u32,
    pub run_id: String,
    pub repo_root: String,
    pub target_branch: String,
    pub base_commit: String,
    pub router_url: String,
    pub pool: String,
    pub review_pool: String,
    pub created_at: String,
    pub updated_at: String,
    pub tickets: Vec<Ticket>,
    #[serde(default)]
    pub events: Vec<LedgerEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintError {
    pub ticket_id: String,
    pub reason: String,
}

pub fn now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn ledger_dir(repo_root: &Path, run_id: &str) -> PathBuf {
    repo_root.join(".agents").join("swarm").join(run_id)
}

pub fn ledger_path(repo_root: &Path, run_id: &str) -> PathBuf {
    ledger_dir(repo_root, run_id).join("ledger.json")
}

pub fn ensure_git_exclude(repo_root: &Path) {
    let info_dir = repo_root.join(".git").join("info");
    if !info_dir.exists() {
        return;
    }
    let exclude_path = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(ToString::to_string).collect();
    let mut changed = false;
    for entry in [".agents/swarm/", ".agents/worktrees/", ".agents/targets/"] {
        if !lines.iter().any(|l| l.trim() == entry) {
            lines.push(entry.to_string());
            changed = true;
        }
    }
    if changed {
        let mut out = lines.join("\n");
        if !out.ends_with('\n') {
            out.push('\n');
        }
        let _ = fs::write(&exclude_path, out);
    }
}

fn norm_path(p: &str) -> String {
    let s = p.trim().trim_start_matches("./").replace('\\', "/");
    s.trim_end_matches('/').to_string()
}

/// True when two owned-file patterns overlap (exact match or directory-prefix containment).
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let na = norm_path(a);
    let nb = norm_path(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    na.starts_with(&format!("{nb}/")) || nb.starts_with(&format!("{na}/"))
}

pub fn owned_sets_overlap(a: &[String], b: &[String]) -> bool {
    a.iter()
        .any(|pa| b.iter().any(|pb| paths_overlap(pa, pb)))
}

pub fn lint_tickets(repo_root: &Path, tickets: &[Ticket]) -> Vec<LintError> {
    let mut errs = Vec::new();
    let mut seen_ids = HashSet::new();
    let id_set: HashSet<&str> = tickets.iter().map(|t| t.id.as_str()).collect();

    for t in tickets {
        if t.id.trim().is_empty() {
            errs.push(LintError {
                ticket_id: "<empty>".into(),
                reason: "ticket id must not be empty".into(),
            });
            continue;
        }
        if !seen_ids.insert(t.id.as_str()) {
            errs.push(LintError {
                ticket_id: t.id.clone(),
                reason: "duplicate ticket id".into(),
            });
        }
        if t.owned_files.is_empty() {
            errs.push(LintError {
                ticket_id: t.id.clone(),
                reason: "owned_files must not be empty".into(),
            });
        }
        if t.verify_cmd.trim().is_empty() {
            errs.push(LintError {
                ticket_id: t.id.clone(),
                reason: "verify_cmd must not be empty".into(),
            });
        }
        for dep in &t.depends_on {
            if !id_set.contains(dep.as_str()) {
                errs.push(LintError {
                    ticket_id: t.id.clone(),
                    reason: format!("depends_on references unknown ticket '{dep}'"),
                });
            }
        }
        let bpath = if Path::new(&t.brief_path).is_absolute() {
            PathBuf::from(&t.brief_path)
        } else {
            repo_root.join(&t.brief_path)
        };
        match fs::read_to_string(&bpath) {
            Err(e) => errs.push(LintError {
                ticket_id: t.id.clone(),
                reason: format!("unreadable brief_path '{}': {e}", t.brief_path),
            }),
            Ok(body) => {
                let lower = body.to_ascii_lowercase();
                for banned in [
                    "gh issue view",
                    "if they are",
                    "figure out the layout",
                    "survey the repo",
                ] {
                    if lower.contains(banned) {
                        errs.push(LintError {
                            ticket_id: t.id.clone(),
                            reason: format!(
                                "brief contains banned anti-doer phrase '{banned}' (Scout/Brain must resolve before Doer dispatch)"
                            ),
                        });
                    }
                }
            }
        }
    }
    errs
}

impl SwarmLedger {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read ledger {}", path.display()))?;
        serde_json::from_str(&raw).with_context(|| format!("parse ledger {}", path.display()))
    }

    pub fn save_atomic(&mut self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        self.updated_at = now_iso();
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        {
            let mut fh = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp)?;
            fh.write_all(&bytes)?;
            fh.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn push_event(&mut self, ticket_id: Option<&str>, event: impl Into<String>) {
        self.events.push(LedgerEvent {
            at: now_iso(),
            ticket_id: ticket_id.map(ToString::to_string),
            event: event.into(),
        });
    }

    pub fn claim_next(&mut self, slot: &str) -> Option<Ticket> {
        let merged_ids: HashSet<String> = self
            .tickets
            .iter()
            .filter(|t| t.status == TicketStatus::Merged)
            .map(|t| t.id.clone())
            .collect();

        let active_files: Vec<String> = self
            .tickets
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TicketStatus::Claimed | TicketStatus::Verifying | TicketStatus::Reviewing
                )
            })
            .flat_map(|t| t.owned_files.iter().cloned())
            .collect();

        let best_idx = self
            .tickets
            .iter()
            .enumerate()
            .filter(|(_, t)| t.status == TicketStatus::Queued)
            .filter(|(_, t)| t.depends_on.iter().all(|d| merged_ids.contains(d)))
            .filter(|(_, t)| !owned_sets_overlap(&t.owned_files, &active_files))
            .max_by(|(ia, a), (ib, b)| a.priority.cmp(&b.priority).then_with(|| ib.cmp(ia)))
            .map(|(i, _)| i)?;

        let run_id = self.run_id.clone();
        let t = &mut self.tickets[best_idx];
        t.status = TicketStatus::Claimed;
        t.assigned_slot = Some(slot.to_string());
        t.branch = Some(format!("swarm/{run_id}/{}", t.id));
        t.attempts += 1;
        let cloned = t.clone();
        self.push_event(Some(&cloned.id), format!("claimed by {slot}"));
        Some(cloned)
    }

    pub fn recover_stale_claims(&mut self) -> usize {
        let mut count = 0usize;
        for t in &mut self.tickets {
            if matches!(
                t.status,
                TicketStatus::Claimed | TicketStatus::Verifying | TicketStatus::Reviewing
            ) {
                t.status = TicketStatus::Queued;
                t.assigned_slot = None;
                count += 1;
            }
        }
        if count > 0 {
            self.push_event(None, format!("recovered {count} stale in-flight claims"));
        }
        count
    }

    pub fn counts(&self) -> HashMap<&'static str, usize> {
        let mut m = HashMap::from([
            ("queued", 0),
            ("active", 0),
            ("merged", 0),
            ("escalated", 0),
            ("blocked", 0),
        ]);
        for t in &self.tickets {
            let key = match t.status {
                TicketStatus::Queued => "queued",
                TicketStatus::Claimed | TicketStatus::Verifying | TicketStatus::Reviewing => {
                    "active"
                }
                TicketStatus::Merged => "merged",
                TicketStatus::Escalated => "escalated",
                TicketStatus::Blocked => "blocked",
            };
            *m.entry(key).or_insert(0) += 1;
        }
        m
    }

    pub fn all_terminal(&self) -> bool {
        self.tickets.iter().all(|t| {
            matches!(
                t.status,
                TicketStatus::Merged | TicketStatus::Escalated | TicketStatus::Blocked
            )
        })
    }
}

pub fn with_locked_ledger<F, R>(path: &Path, f: F) -> Result<R>
where
    F: FnOnce(&mut SwarmLedger) -> Result<R>,
{
    let lock_path = path.with_extension("json.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _lock = acquire_file_lock(&lock_path)?;
    let mut ledger = SwarmLedger::load(path)?;
    let res = f(&mut ledger)?;
    ledger.save_atomic(path)?;
    Ok(res)
}

#[cfg(unix)]
fn acquire_file_lock(lock_path: &Path) -> Result<FileLockGuard> {
    use std::os::unix::io::AsRawFd;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(anyhow!("flock failed on {}", lock_path.display()));
    }
    Ok(FileLockGuard { file })
}

#[cfg(not(unix))]
fn acquire_file_lock(lock_path: &Path) -> Result<FileLockGuard> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)?;
    Ok(FileLockGuard { file })
}

struct FileLockGuard {
    file: fs::File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            use std::os::unix::io::AsRawFd;
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
