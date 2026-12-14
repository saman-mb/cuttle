use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

use crate::swarm::ledger::{owned_sets_overlap, with_locked_ledger, TicketStatus};

#[derive(Debug, Clone)]
pub struct HandoffItem {
    pub ticket_id: String,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub author_model: Option<String>,
    pub author_family: Option<String>,
}

fn git_out(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").current_dir(cwd).args(args).output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub async fn run_integrator(
    mut rx: mpsc::Receiver<HandoffItem>,
    ledger_path: PathBuf,
    repo_root: PathBuf,
    target_branch: String,
    wakeup: std::sync::Arc<Notify>,
) {
    let verify_target_dir = repo_root.join(".agents").join("targets").join("integrator");
    let _ = std::fs::create_dir_all(&verify_target_dir);
    let int_wt = repo_root.join(".agents").join("worktrees").join("integrator");
    if !int_wt.exists() {
        let _ = std::fs::create_dir_all(int_wt.parent().unwrap());
        let _ = git_out(
            &repo_root,
            &[
                "worktree",
                "add",
                "--detach",
                &int_wt.to_string_lossy(),
                &target_branch,
            ],
        );
    }

    while let Some(item) = rx.recv().await {
        let ticket_opt = with_locked_ledger(&ledger_path, |l| {
            let t = l
                .tickets
                .iter_mut()
                .find(|t| t.id == item.ticket_id)
                .ok_or_else(|| anyhow!("missing ticket {}", item.ticket_id))?;
            t.status = TicketStatus::Verifying;
            t.author_model = item.author_model.clone();
            t.author_family = item.author_family.clone();
            Ok(t.clone())
        });
        let Ok(ticket) = ticket_opt else {
            wakeup.notify_one();
            continue;
        };

        // 1. Auto-commit owned_files in the slot worktree if dirty, then detach
        // so `int_wt` can check out `item.branch` cleanly.
        let status_out = git_out(&item.worktree_path, &["status", "--porcelain"]).unwrap_or_default();
        if !status_out.is_empty() {
            let mut add_args = vec!["add", "--"];
            for f in &ticket.owned_files {
                add_args.push(f.as_str());
            }
            let _ = git_out(&item.worktree_path, &add_args);
            let staged = git_out(&item.worktree_path, &["diff", "--cached", "--name-only"])
                .unwrap_or_default();
            if !staged.trim().is_empty() {
                let _ = git_out(
                    &item.worktree_path,
                    &["commit", "-m", &format!("swarm({}): {}", ticket.id, ticket.title)],
                );
            }
            let _ = git_out(&item.worktree_path, &["clean", "-fd"]);
        }
        let _ = git_out(&item.worktree_path, &["checkout", "--detach", "HEAD"]);

        // 2. Switch integrator worktree to item.branch and verify only owned_files were modified.
        if let Err(e) = git_out(&int_wt, &["checkout", "-f", &item.branch]) {
            let _ = with_locked_ledger(&ledger_path, |l| {
                if let Some(t) = l.tickets.iter_mut().find(|t| t.id == ticket.id) {
                    t.status = TicketStatus::Blocked;
                    t.last_error = Some(format!("integrator checkout failed: {e}"));
                }
                Ok(())
            });
            wakeup.notify_one();
            continue;
        }
        let _ = git_out(&int_wt, &["clean", "-fd"]);

        let changed = git_out(
            &int_wt,
            &["diff", "--name-only", &format!("{target_branch}...{}", item.branch)],
        )
        .unwrap_or_default();
        let changed_files: Vec<String> = changed
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let stray: Vec<String> = changed_files
            .iter()
            .filter(|f| !owned_sets_overlap(&[(*f).clone()], &ticket.owned_files))
            .cloned()
            .collect();
        if !stray.is_empty() {
            let _ = with_locked_ledger(&ledger_path, |l| {
                if let Some(t) = l.tickets.iter_mut().find(|t| t.id == ticket.id) {
                    t.status = TicketStatus::Escalated;
                    t.last_error = Some(format!("edited outside owned_files: {}", stray.join(", ")));
                    l.push_event(Some(&ticket.id), "escalated: stray file edit");
                }
                Ok(())
            });
            wakeup.notify_one();
            continue;
        }

        // 3. Rebase onto latest target_branch.
        if let Err(e) = git_out(&int_wt, &["rebase", &target_branch]) {
            let _ = git_out(&int_wt, &["rebase", "--abort"]);
            let _ = with_locked_ledger(&ledger_path, |l| {
                if let Some(t) = l.tickets.iter_mut().find(|t| t.id == ticket.id) {
                    if t.attempts < t.max_attempts {
                        t.status = TicketStatus::Queued;
                        t.assigned_slot = None;
                        t.last_error = Some(format!("rebase conflict, retrying: {e}"));
                        l.push_event(Some(&ticket.id), "re-queued after rebase conflict");
                    } else {
                        t.status = TicketStatus::Blocked;
                        t.last_error = Some(format!("rebase conflict: {e}"));
                        l.push_event(Some(&ticket.id), "blocked: rebase conflict");
                    }
                }
                Ok(())
            });
            wakeup.notify_one();
            continue;
        }

        // 4. Bounded slice verification (hard 90s cap).
        let verify_ok = tokio::time::timeout(
            Duration::from_secs(90),
            tokio::process::Command::new("sh")
                .arg("-c")
                .arg(&ticket.verify_cmd)
                .current_dir(&int_wt)
                .env("CARGO_TARGET_DIR", &verify_target_dir)
                .output(),
        )
        .await;

        let verify_passed = matches!(verify_ok, Ok(Ok(ref o)) if o.status.success());
        if !verify_passed {
            let detail = match &verify_ok {
                Err(_) => "verify_cmd timed out after 90s".to_string(),
                Ok(Err(e)) => format!("verify_cmd spawn failed: {e}"),
                Ok(Ok(out)) => {
                    let combined = format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stderr),
                        String::from_utf8_lossy(&out.stdout)
                    );
                    let trimmed = combined.trim();
                    if trimmed.is_empty() {
                        format!("verify_cmd exited with {}", out.status)
                    } else {
                        let tail: String = trimmed
                            .chars()
                            .rev()
                            .take(1500)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        tail
                    }
                }
            };
            let _ = with_locked_ledger(&ledger_path, |l| {
                if let Some(t) = l.tickets.iter_mut().find(|t| t.id == ticket.id) {
                    if t.attempts < t.max_attempts {
                        t.status = TicketStatus::Queued;
                        t.assigned_slot = None;
                        t.last_error = Some(format!("verify_cmd failed; re-queued:\n{detail}"));
                        l.push_event(Some(&ticket.id), "re-queued: verify_cmd failed");
                    } else {
                        t.status = TicketStatus::Escalated;
                        t.last_error = Some(format!("verify_cmd failed after max_attempts:\n{detail}"));
                        l.push_event(Some(&ticket.id), "escalated: verify_cmd failed");
                    }
                }
                Ok(())
            });
            wakeup.notify_one();
            continue;
        }

        // 5. Fast-forward merge onto target_branch in repo_root.
        let merge_res = git_out(&repo_root, &["merge", "--ff-only", &item.branch]);
        match merge_res {
            Ok(_) => {
                let sha = git_out(&repo_root, &["rev-parse", "--short", "HEAD"]).ok();
                let _ = git_out(&repo_root, &["branch", "-d", &item.branch]);
                let _ = with_locked_ledger(&ledger_path, |l| {
                    if let Some(t) = l.tickets.iter_mut().find(|t| t.id == ticket.id) {
                        t.status = TicketStatus::Merged;
                        t.assigned_slot = None;
                        t.handoff_commit = sha.clone();
                        t.last_error = None;
                        l.push_event(Some(&ticket.id), "merged onto trunk");
                    }
                    Ok(())
                });
            }
            Err(e) => {
                let _ = with_locked_ledger(&ledger_path, |l| {
                    if let Some(t) = l.tickets.iter_mut().find(|t| t.id == ticket.id) {
                        t.status = TicketStatus::Blocked;
                        t.last_error = Some(format!("ff-merge failed: {e}"));
                        l.push_event(Some(&ticket.id), "blocked: ff-merge failed");
                    }
                    Ok(())
                });
            }
        }
        wakeup.notify_one();
    }
}
