use anyhow::{anyhow, Result};
use clap::Subcommand;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::swarm::ledger::{
    ensure_git_exclude, ledger_path, lint_tickets, now_iso, with_locked_ledger, SwarmLedger,
    Ticket, TicketStatus,
};
use crate::swarm::{cleanup_pool, run_swarm, RunnerKind, SwarmRunConfig};

#[derive(Subcommand)]
pub enum SwarmCmd {
    /// Initialize a work-stealing swarm ledger from a DAG JSON file
    Init {
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        tickets: PathBuf,
        #[arg(long, default_value = "main")]
        target_branch: String,
        #[arg(long, default_value = "local-coder")]
        pool: String,
        #[arg(long, default_value = "local-review")]
        review_pool: String,
        #[arg(long, default_value = "http://127.0.0.1:4000")]
        router: String,
        #[arg(long)]
        allow_unlinted: bool,
    },
    /// Run the work-stealing swarm until all non-blocked tickets finish
    Run {
        run_id: String,
        #[arg(long, default_value = "auto")]
        slots: String,
        #[arg(long, default_value = "pi")]
        runner: String,
    },
    /// Show swarm ledger status
    Status {
        run_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Recover stale in-flight claims and resume a swarm run
    Resume {
        run_id: String,
        #[arg(long, default_value = "auto")]
        slots: String,
        #[arg(long, default_value = "pi")]
        runner: String,
    },
    /// Atomically claim the next unblocked ticket for a slot (interactive harness hook)
    Next {
        run_id: String,
        #[arg(long)]
        slot: String,
    },
    /// Mark a claimed ticket complete or escalated (interactive harness hook)
    Complete {
        run_id: String,
        ticket_id: String,
        #[arg(long)]
        status: String,
        #[arg(long)]
        commit: Option<String>,
        #[arg(long)]
        error: Option<String>,
    },
    /// Clean up warm worktree pool slots
    Clean { run_id: String },
}

fn repo_root() -> Result<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("not inside a git repository"));
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&out.stdout).trim(),
    ))
}

fn head_sha(root: &Path) -> String {
    Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub async fn cmd_swarm(cmd: SwarmCmd) -> Result<()> {
    let root = repo_root()?;
    match cmd {
        SwarmCmd::Init {
            run_id,
            tickets,
            target_branch,
            pool,
            review_pool,
            router,
            allow_unlinted,
        } => {
            ensure_git_exclude(&root);
            let raw = std::fs::read_to_string(&tickets)?;
            let parsed: Vec<Ticket> = serde_json::from_str(&raw)?;
            if !allow_unlinted {
                let errs = lint_tickets(&root, &parsed);
                if !errs.is_empty() {
                    for e in &errs {
                        eprintln!("lint error [{}]: {}", e.ticket_id, e.reason);
                    }
                    return Err(anyhow!("{} work-order lint error(s)", errs.len()));
                }
            }
            let lpath = ledger_path(&root, &run_id);
            let ts = now_iso();
            let mut ledger = SwarmLedger {
                schema_version: 2,
                run_id: run_id.clone(),
                repo_root: root.to_string_lossy().into_owned(),
                target_branch,
                base_commit: head_sha(&root),
                router_url: router,
                pool,
                review_pool,
                created_at: ts.clone(),
                updated_at: ts,
                tickets: parsed,
                events: Vec::new(),
            };
            ledger.push_event(None, "initialized");
            ledger.save_atomic(&lpath)?;
            println!(
                "swarm '{}' initialized ({} tickets) -> {}",
                run_id,
                ledger.tickets.len(),
                lpath.display()
            );
        }
        SwarmCmd::Run {
            run_id,
            slots,
            runner,
        } => {
            let lpath = ledger_path(&root, &run_id);
            let fixed_slots = if slots == "auto" {
                None
            } else {
                Some(slots.parse::<usize>()?)
            };
            let cfg = SwarmRunConfig {
                ledger_path: lpath,
                runner: RunnerKind::parse(&runner),
                fixed_slots,
                ..Default::default()
            };
            let final_ledger = run_swarm(cfg).await?;
            let c = final_ledger.counts();
            println!(
                "swarm '{}' finished: merged={} escalated={} blocked={} queued={}",
                run_id,
                c.get("merged").copied().unwrap_or(0),
                c.get("escalated").copied().unwrap_or(0),
                c.get("blocked").copied().unwrap_or(0),
                c.get("queued").copied().unwrap_or(0),
            );
        }
        SwarmCmd::Resume {
            run_id,
            slots,
            runner,
        } => {
            let lpath = ledger_path(&root, &run_id);
            let recovered = with_locked_ledger(&lpath, |l| Ok(l.recover_stale_claims()))?;
            println!("recovered {recovered} stale claim(s)");
            let fixed_slots = if slots == "auto" {
                None
            } else {
                Some(slots.parse::<usize>()?)
            };
            let cfg = SwarmRunConfig {
                ledger_path: lpath,
                runner: RunnerKind::parse(&runner),
                fixed_slots,
                ..Default::default()
            };
            let final_ledger = run_swarm(cfg).await?;
            let c = final_ledger.counts();
            println!(
                "swarm '{}' resumed & finished: merged={} escalated={} blocked={}",
                run_id,
                c.get("merged").copied().unwrap_or(0),
                c.get("escalated").copied().unwrap_or(0),
                c.get("blocked").copied().unwrap_or(0),
            );
        }
        SwarmCmd::Status { run_id, json: as_json } => {
            let lpath = ledger_path(&root, &run_id);
            let ledger = SwarmLedger::load(&lpath)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&ledger)?);
            } else {
                let c = ledger.counts();
                println!(
                    "swarm '{}': merged={} active={} queued={} escalated={} blocked={}",
                    run_id,
                    c.get("merged").copied().unwrap_or(0),
                    c.get("active").copied().unwrap_or(0),
                    c.get("queued").copied().unwrap_or(0),
                    c.get("escalated").copied().unwrap_or(0),
                    c.get("blocked").copied().unwrap_or(0),
                );
            }
        }
        SwarmCmd::Next { run_id, slot } => {
            let lpath = ledger_path(&root, &run_id);
            let next = with_locked_ledger(&lpath, |l| Ok(l.claim_next(&slot)))?;
            println!("{}", serde_json::to_string_pretty(&json!({ "ticket": next }))?);
        }
        SwarmCmd::Complete {
            run_id,
            ticket_id,
            status,
            commit,
            error,
        } => {
            let lpath = ledger_path(&root, &run_id);
            with_locked_ledger(&lpath, |l| {
                let t = l
                    .tickets
                    .iter_mut()
                    .find(|t| t.id == ticket_id)
                    .ok_or_else(|| anyhow!("unknown ticket '{ticket_id}'"))?;
                t.status = match status.as_str() {
                    "merged" => TicketStatus::Merged,
                    "escalated" => TicketStatus::Escalated,
                    "blocked" => TicketStatus::Blocked,
                    "queued" => TicketStatus::Queued,
                    _ => TicketStatus::Verifying,
                };
                if commit.is_some() {
                    t.handoff_commit = commit;
                }
                if error.is_some() {
                    t.last_error = error;
                }
                t.assigned_slot = None;
                l.push_event(Some(&ticket_id), format!("marked {status}"));
                Ok(())
            })?;
        }
        SwarmCmd::Clean { run_id } => {
            let removed = cleanup_pool(&root)?;
            println!("cleaned {removed} warm worktree slot(s) for '{run_id}'");
        }
    }
    Ok(())
}
