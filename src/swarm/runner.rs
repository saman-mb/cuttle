use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinSet;

use crate::swarm::integrator::{run_integrator, HandoffItem};
use crate::swarm::ledger::{with_locked_ledger, SwarmLedger, Ticket, TicketStatus};
use crate::swarm::worktree_pool::ensure_slot;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerKind {
    Pi,
    Opencode,
    Cmd(String),
}

impl RunnerKind {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "pi" => Self::Pi,
            "opencode" => Self::Opencode,
            other => Self::Cmd(other.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SwarmRunConfig {
    pub ledger_path: PathBuf,
    pub runner: RunnerKind,
    pub fixed_slots: Option<usize>,
    pub circuit_breaker_turns: u32,
    pub circuit_breaker_secs: u64,
    pub ticket_timeout_secs: u64,
}

impl Default for SwarmRunConfig {
    fn default() -> Self {
        Self {
            ledger_path: PathBuf::new(),
            runner: RunnerKind::Pi,
            fixed_slots: None,
            circuit_breaker_turns: 8,
            circuit_breaker_secs: 300,
            ticket_timeout_secs: 1200,
        }
    }
}

const DOER_SYSTEM_PROMPT: &str = "\
You are a pure Doer executing a pre-designed Work Order. All architecture decisions are already made.\n\
Rules:\n\
1. Do NOT run `gh`, do NOT re-survey the repo, do NOT sleep or poll.\n\
2. Read only the target sections in 1-2 calls, apply edits immediately.\n\
3. Run ONLY the exact `verify_cmd` in your work order.\n\
4. Verify only your `owned_files` changed, then stop.";

#[derive(Debug)]
struct WorkerOutcome {
    slot_id: String,
    ticket_id: String,
    worktree_path: PathBuf,
    branch: String,
    success: bool,
    circuit_broken: Option<String>,
    author_model: Option<String>,
}

async fn fetch_capacity(client: &reqwest::Client, router_url: &str, pool: &str) -> (usize, usize, f64) {
    let url = format!("{}/capacity", router_url.trim_end_matches('/'));
    if let Ok(resp) = client.get(&url).timeout(Duration::from_secs(2)).send().await {
        if let Ok(v) = resp.json::<Value>().await {
            let p = &v["pools"][pool];
            let hw = p["hardware_slots"].as_u64().unwrap_or(4).max(1) as usize;
            let rec = p["recommended_workers"].as_u64().unwrap_or(hw as u64).max(1) as usize;
            let q_p50 = v["queue_wait_p50_ms"].as_f64().unwrap_or(0.0);
            return (hw, rec, q_p50);
        }
    }
    (4, 6, 0.0)
}

async fn warm_pool(client: &reqwest::Client, router_url: &str, pool: &str) {
    let url = format!("{}/pools/{}/warm", router_url.trim_end_matches('/'), pool);
    let _ = client.post(&url).timeout(Duration::from_secs(10)).send().await;
}

async fn run_one_worker(
    cfg: SwarmRunConfig,
    slot_id: String,
    ticket: Ticket,
    repo_root: PathBuf,
    target_branch: String,
    pool: String,
) -> WorkerOutcome {
    let branch = ticket
        .branch
        .clone()
        .unwrap_or_else(|| format!("swarm/{}", ticket.id));
    let slot = match ensure_slot(&repo_root, &slot_id, &target_branch, &branch) {
        Ok(s) => s,
        Err(e) => {
            return WorkerOutcome {
                slot_id,
                ticket_id: ticket.id,
                worktree_path: repo_root,
                branch,
                success: false,
                circuit_broken: Some(format!("worktree setup failed: {e}")),
                author_model: None,
            };
        }
    };

    let bpath = if Path::new(&ticket.brief_path).is_absolute() {
        PathBuf::from(&ticket.brief_path)
    } else {
        repo_root.join(&ticket.brief_path)
    };
    let brief_body = std::fs::read_to_string(&bpath).unwrap_or_default();
    let retry_prefix = if ticket.attempts > 1 {
        ticket
            .last_error
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|err| format!("PREVIOUS ATTEMPT FAILED (fix this exact issue):\n{err}\n\n"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let prompt = format!(
        "{retry_prefix}WORKTREE: {}\nOWNED FILES: {}\nVERIFY CMD: {}\n\n{}",
        slot.worktree_path.display(),
        ticket.owned_files.join(", "),
        ticket.verify_cmd,
        brief_body
    );

    let mut cmd = match &cfg.runner {
        RunnerKind::Pi => {
            let mut c = Command::new("pi");
            c.args([
                "-p",
                "--mode",
                "json",
                "--no-session",
                "--no-extensions",
                "--no-mcp",
                "--no-skills",
                "--no-prompt-templates",
                "--no-themes",
                "--provider",
                "gateway",
                "--model",
                &format!("pool/{pool}"),
                "--thinking",
                "low",
                "--tools",
                "read,grep,edit,write,bash",
                "--system-prompt",
                DOER_SYSTEM_PROMPT,
                &prompt,
            ]);
            c
        }
        RunnerKind::Opencode => {
            let mut c = Command::new("opencode");
            c.args(["run", "--model", &format!("litellm/pool/{pool}"), &prompt]);
            c
        }
        RunnerKind::Cmd(bin) => {
            let mut c = Command::new("sh");
            c.arg("-c").arg(bin);
            c.env("CUTTLE_TICKET_ID", &ticket.id);
            c.env("CUTTLE_TICKET_BRANCH", &branch);
            c.env("CUTTLE_OWNED_FILES", ticket.owned_files.join(","));
            c.env("CUTTLE_VERIFY_CMD", &ticket.verify_cmd);
            c
        }
    };

    cmd.current_dir(&slot.worktree_path)
        .env("CARGO_TARGET_DIR", &slot.target_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let Ok(mut child) = cmd.spawn() else {
        return WorkerOutcome {
            slot_id,
            ticket_id: ticket.id,
            worktree_path: slot.worktree_path,
            branch,
            success: false,
            circuit_broken: Some("failed to spawn worker process".into()),
            author_model: None,
        };
    };

    let stdout = child.stdout.take();
    let mut lines = stdout.map(|s| BufReader::new(s).lines());
    let start = Instant::now();
    let mut turns: u32 = 0;
    let mut edits: u32 = 0;
    let mut empty_turns: u32 = 0;
    let mut breaker_reason: Option<String> = None;

    loop {
        if start.elapsed().as_secs() >= cfg.ticket_timeout_secs {
            breaker_reason = Some(format!("ticket timeout ({}s)", cfg.ticket_timeout_secs));
            let _ = child.kill().await;
            break;
        }
        if edits == 0 && start.elapsed().as_secs() >= cfg.circuit_breaker_secs {
            breaker_reason = Some(format!(
                "NEEDS_TIGHTER_BLUEPRINT: 0 edits after {}s",
                cfg.circuit_breaker_secs
            ));
            let _ = child.kill().await;
            break;
        }

        tokio::select! {
            res = async {
                match lines.as_mut() {
                    Some(l) => l.next_line().await,
                    None => Ok(None),
                }
            } => {
                match res {
                    Ok(Some(line)) => {
                        if let Ok(ev) = serde_json::from_str::<Value>(&line) {
                            let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            if ev_type == "tool_execution_start" || ev_type == "tool_call" {
                                let tname = ev.get("toolName")
                                    .or_else(|| ev.get("name"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if matches!(tname, "edit" | "write") {
                                    edits += 1;
                                }
                            } else if ev_type == "turn_end" {
                                turns += 1;
                                if edits == 0 && turns >= cfg.circuit_breaker_turns {
                                    breaker_reason = Some(format!(
                                        "NEEDS_TIGHTER_BLUEPRINT: 0 edits after {turns} turns"
                                    ));
                                    let _ = child.kill().await;
                                    break;
                                }
                                if ev.get("toolCalls").and_then(|v| v.as_array()).is_some_and(|a| a.is_empty())
                                    && ev.get("content").and_then(|v| v.as_str()).is_some_and(|s| s.trim().is_empty())
                                {
                                    empty_turns += 1;
                                    if empty_turns >= 2 {
                                        breaker_reason = Some("NEEDS_TIGHTER_BLUEPRINT: 2 consecutive empty turns".into());
                                        let _ = child.kill().await;
                                        break;
                                    }
                                } else {
                                    empty_turns = 0;
                                }
                            }
                        }
                    }
                    Ok(None) | Err(_) => {
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }

    let status_ok = child.wait().await.is_ok_and(|s| s.success());
    let success = breaker_reason.is_none() && status_ok;

    WorkerOutcome {
        slot_id,
        ticket_id: ticket.id,
        worktree_path: slot.worktree_path,
        branch,
        success,
        circuit_broken: breaker_reason,
        author_model: Some(format!("pool/{pool}")),
    }
}

pub async fn run_swarm(cfg: SwarmRunConfig) -> Result<SwarmLedger> {
    let initial = SwarmLedger::load(&cfg.ledger_path)?;
    let repo_root = PathBuf::from(&initial.repo_root);
    let target_branch = initial.target_branch.clone();
    let router_url = initial.router_url.clone();
    let pool = initial.pool.clone();

    let client = reqwest::Client::builder().no_proxy().build()?;
    warm_pool(&client, &router_url, &pool).await;

    let (hw_slots, rec_workers, _) = fetch_capacity(&client, &router_url, &pool).await;
    let mut target_concurrency = cfg.fixed_slots.unwrap_or(rec_workers).max(1);
    let max_slots = cfg.fixed_slots.unwrap_or((hw_slots * 2).max(2));

    let wakeup = Arc::new(Notify::new());
    let (tx, rx) = mpsc::channel::<HandoffItem>(64);
    let int_handle = tokio::spawn(run_integrator(
        rx,
        cfg.ledger_path.clone(),
        repo_root.clone(),
        target_branch.clone(),
        Arc::clone(&wakeup),
    ));

    let mut free_slots: Vec<String> = (1..=max_slots).map(|i| format!("slot-{i:02}")).collect();
    free_slots.reverse();
    let mut join_set: JoinSet<WorkerOutcome> = JoinSet::new();
    let mut last_aimd = Instant::now();

    loop {
        // AIMD capacity tuning every 15s when not fixed.
        if cfg.fixed_slots.is_none() && last_aimd.elapsed() >= Duration::from_secs(15) {
            last_aimd = Instant::now();
            let (hw, _rec, q_p50) = fetch_capacity(&client, &router_url, &pool).await;
            if q_p50 > 4000.0 && target_concurrency > hw.max(1) {
                target_concurrency -= 1;
            } else if q_p50 < 500.0 && target_concurrency < max_slots {
                target_concurrency += 1;
            }
        }

        // Fill up to target_concurrency immediately (zero wave barriers).
        while join_set.len() < target_concurrency {
            let Some(slot_id) = free_slots.pop() else {
                break;
            };
            let claimed = with_locked_ledger(&cfg.ledger_path, |l| Ok(l.claim_next(&slot_id)))?;
            let Some(ticket) = claimed else {
                free_slots.push(slot_id);
                break;
            };
            let cfg_c = cfg.clone();
            let rr = repo_root.clone();
            let tb = target_branch.clone();
            let pl = pool.clone();
            join_set.spawn(async move { run_one_worker(cfg_c, slot_id, ticket, rr, tb, pl).await });
        }

        let ledger_now = SwarmLedger::load(&cfg.ledger_path)?;
        if ledger_now.all_terminal() && join_set.is_empty() {
            break;
        }
        if join_set.is_empty() {
            // No active workers; wait briefly for integrator to finish merging & unblocking.
            let counts = ledger_now.counts();
            if counts.get("active").copied().unwrap_or(0) == 0
                && counts.get("queued").copied().unwrap_or(0) > 0
            {
                // Check if remaining queued tickets are deadlocked on escalated/blocked deps.
                let any_claimable = with_locked_ledger(&cfg.ledger_path, |l| {
                    if let Some(t) = l.claim_next("probe") {
                        if let Some(orig) = l.tickets.iter_mut().find(|x| x.id == t.id) {
                            orig.status = TicketStatus::Queued;
                            orig.assigned_slot = None;
                            orig.attempts = orig.attempts.saturating_sub(1);
                        }
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                })?;
                if !any_claimable {
                    let _ = with_locked_ledger(&cfg.ledger_path, |l| {
                        for t in &mut l.tickets {
                            if t.status == TicketStatus::Queued {
                                t.status = TicketStatus::Blocked;
                                t.last_error = Some("dependencies blocked or escalated".into());
                            }
                        }
                        Ok(())
                    });
                    break;
                }
            }
        }

        tokio::select! {
            Some(res) = join_set.join_next(), if !join_set.is_empty() => {
                if let Ok(outcome) = res {
                    free_slots.push(outcome.slot_id.clone());
                    if outcome.success {
                        let _ = tx.send(HandoffItem {
                            ticket_id: outcome.ticket_id,
                            worktree_path: outcome.worktree_path,
                            branch: outcome.branch,
                            author_model: outcome.author_model,
                            author_family: None,
                        }).await;
                    } else {
                        let _ = with_locked_ledger(&cfg.ledger_path, |l| {
                            if let Some(t) = l.tickets.iter_mut().find(|t| t.id == outcome.ticket_id) {
                                t.status = TicketStatus::Escalated;
                                t.assigned_slot = None;
                                t.last_error = outcome.circuit_broken.or_else(|| Some("worker exited non-zero".into()));
                                l.push_event(Some(&outcome.ticket_id), "escalated by runner");
                            }
                            Ok(())
                        });
                    }
                }
            }
            _ = wakeup.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }

    drop(tx);
    let _ = int_handle.await;
    SwarmLedger::load(&cfg.ledger_path)
}
