use anyhow::{anyhow, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct SlotEnv {
    pub slot_id: String,
    pub worktree_path: PathBuf,
    pub target_dir: PathBuf,
    pub branch: String,
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .with_context(|| format!("git {} in {}", args.join(" "), cwd.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Ensure a reusable warm worktree exists for `slot_id` and reset it cleanly
/// onto `ticket_branch` branched from `target_branch`, preserving `CARGO_TARGET_DIR`.
pub fn ensure_slot(
    repo_root: &Path,
    slot_id: &str,
    target_branch: &str,
    ticket_branch: &str,
) -> Result<SlotEnv> {
    let worktree_path = repo_root.join(".agents").join("worktrees").join(slot_id);
    let target_dir = repo_root.join(".agents").join("targets").join(slot_id);
    fs::create_dir_all(&target_dir)?;

    if !worktree_path.exists() {
        if let Some(parent) = worktree_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let wt_str = worktree_path.to_string_lossy().into_owned();
        run_git(
            repo_root,
            &["worktree", "add", "--detach", &wt_str, target_branch],
        )?;
    }

    run_git(
        &worktree_path,
        &["checkout", "-B", ticket_branch, target_branch],
    )?;
    run_git(&worktree_path, &["clean", "-fd"])?;

    Ok(SlotEnv {
        slot_id: slot_id.to_string(),
        worktree_path,
        target_dir,
        branch: ticket_branch.to_string(),
    })
}

/// Remove only `.agents/worktrees/slot-*` worktrees created by `cuttle swarm`
/// (never touches `.worktrees/*` belonging to other sessions).
pub fn cleanup_pool(repo_root: &Path) -> Result<usize> {
    let wt_root = repo_root.join(".agents").join("worktrees");
    if !wt_root.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in fs::read_dir(&wt_root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if !name_s.starts_with("slot-") {
            continue;
        }
        let path_s = entry.path().to_string_lossy().into_owned();
        if run_git(repo_root, &["worktree", "remove", "--force", &path_s]).is_ok() {
            removed += 1;
        }
    }
    let _ = run_git(repo_root, &["worktree", "prune"]);
    Ok(removed)
}
