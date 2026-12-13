use cuttle::swarm::ledger::{
    ledger_path, lint_tickets, now_iso, paths_overlap, with_locked_ledger, SwarmLedger, Ticket,
    TicketStatus,
};
use cuttle::swarm::runner::{run_swarm, RunnerKind, SwarmRunConfig};
use cuttle::swarm::worktree_pool::ensure_slot;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_test_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-b", "main"]);
    git(dir.path(), &["config", "user.email", "test@cuttle.local"]);
    git(dir.path(), &["config", "user.name", "Cuttle Test"]);
    fs::write(dir.path().join("README.md"), "# test\n").unwrap();
    git(dir.path(), &["add", "README.md"]);
    git(dir.path(), &["commit", "-m", "init"]);
    dir
}

fn make_ticket(
    id: &str,
    brief_path: &str,
    owned_files: Vec<&str>,
    depends_on: Vec<&str>,
    priority: i32,
) -> Ticket {
    Ticket {
        id: id.into(),
        title: format!("Ticket {id}"),
        brief_path: brief_path.into(),
        owned_files: owned_files.into_iter().map(ToString::to_string).collect(),
        depends_on: depends_on.into_iter().map(ToString::to_string).collect(),
        verify_cmd: "true".into(),
        priority,
        status: TicketStatus::Queued,
        assigned_slot: None,
        branch: None,
        handoff_commit: None,
        author_model: None,
        author_family: None,
        attempts: 0,
        max_attempts: 2,
        review_rounds: Vec::new(),
        last_error: None,
    }
}

#[test]
fn dag_file_lock_disjoint_claiming_and_unlock_on_merge() {
    assert!(paths_overlap("src/router/server/", "src/router/server/mod.rs"));
    assert!(!paths_overlap("src/a.rs", "src/b.rs"));

    let mut ledger = SwarmLedger {
        schema_version: 2,
        run_id: "r1".into(),
        repo_root: "/tmp".into(),
        target_branch: "main".into(),
        base_commit: "abc".into(),
        router_url: "http://127.0.0.1:4000".into(),
        pool: "local-coder".into(),
        review_pool: "local-review".into(),
        created_at: now_iso(),
        updated_at: now_iso(),
        tickets: vec![
            make_ticket("t1", "b1.md", vec!["src/a.rs"], vec![], 10),
            make_ticket("t2", "b2.md", vec!["src/a.rs"], vec![], 5), // overlaps t1
            make_ticket("t3", "b3.md", vec!["src/b.rs"], vec!["t1"], 8), // depends on t1
            make_ticket("t4", "b4.md", vec!["src/c.rs"], vec![], 1),
        ],
        events: Vec::new(),
    };

    let c1 = ledger.claim_next("slot-01").unwrap();
    assert_eq!(c1.id, "t1");
    let c2 = ledger.claim_next("slot-02").unwrap();
    assert_eq!(c2.id, "t4"); // t2 blocked by file lock, t3 blocked by depends_on
    assert!(ledger.claim_next("slot-03").is_none());

    // Merge t1 -> unlocks both t2 (file lock) and t3 (dependency).
    ledger.tickets[0].status = TicketStatus::Merged;
    let c3 = ledger.claim_next("slot-01").unwrap();
    assert_eq!(c3.id, "t3"); // higher priority than t2
    let c4 = ledger.claim_next("slot-03").unwrap();
    assert_eq!(c4.id, "t2");
}

#[test]
fn work_order_linter_rejects_vague_and_gh_issue_briefs() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("bad.md"),
        "Read `gh issue view 24` and figure out the layout.",
    )
    .unwrap();
    fs::write(dir.path().join("good.md"), "Edit src/a.rs line 10.").unwrap();

    let bad = make_ticket("t-bad", "bad.md", vec!["src/a.rs"], vec![], 1);
    let good = make_ticket("t-good", "good.md", vec!["src/b.rs"], vec![], 1);

    let errs = lint_tickets(dir.path(), &[bad, good]);
    assert!(errs.iter().any(|e| e.ticket_id == "t-bad"));
    assert!(!errs.iter().any(|e| e.ticket_id == "t-good"));
}

#[test]
fn warm_worktree_pool_resets_cleanly_across_sequential_tickets() {
    let repo = init_test_repo();
    let s1 = ensure_slot(repo.path(), "slot-01", "main", "swarm/r/t1").unwrap();
    fs::write(s1.worktree_path.join("scratch.txt"), "dirty").unwrap();
    let s2 = ensure_slot(repo.path(), "slot-01", "main", "swarm/r/t2").unwrap();
    assert!(!s2.worktree_path.join("scratch.txt").exists());
    assert_eq!(s1.target_dir, s2.target_dir);
}

#[test]
fn crash_resume_requeues_stale_claims_without_duplicating_merged() {
    let mut ledger = SwarmLedger {
        schema_version: 2,
        run_id: "r-crash".into(),
        repo_root: "/tmp".into(),
        target_branch: "main".into(),
        base_commit: "abc".into(),
        router_url: "http://127.0.0.1:4000".into(),
        pool: "local-coder".into(),
        review_pool: "local-review".into(),
        created_at: now_iso(),
        updated_at: now_iso(),
        tickets: vec![
            make_ticket("t1", "b1.md", vec!["a.rs"], vec![], 1),
            make_ticket("t2", "b2.md", vec!["b.rs"], vec![], 1),
        ],
        events: Vec::new(),
    };
    ledger.tickets[0].status = TicketStatus::Merged;
    ledger.tickets[1].status = TicketStatus::Claimed;
    ledger.tickets[1].assigned_slot = Some("slot-01".into());

    let n = ledger.recover_stale_claims();
    assert_eq!(n, 1);
    assert_eq!(ledger.tickets[0].status, TicketStatus::Merged);
    assert_eq!(ledger.tickets[1].status, TicketStatus::Queued);
    assert!(ledger.tickets[1].assigned_slot.is_none());
}

#[tokio::test]
async fn circuit_breaker_kills_zero_edit_worker_fast() {
    let repo = init_test_repo();
    let bpath = repo.path().join("b1.md");
    fs::write(&bpath, "Do edit.").unwrap();
    let lpath = ledger_path(repo.path(), "cb-run");
    let mut ledger = SwarmLedger {
        schema_version: 2,
        run_id: "cb-run".into(),
        repo_root: repo.path().to_string_lossy().into_owned(),
        target_branch: "main".into(),
        base_commit: "HEAD".into(),
        router_url: "http://127.0.0.1:49999".into(),
        pool: "local-coder".into(),
        review_pool: "local-review".into(),
        created_at: now_iso(),
        updated_at: now_iso(),
        tickets: vec![make_ticket("t1", "b1.md", vec!["a.txt"], vec![], 1)],
        events: Vec::new(),
    };
    ledger.save_atomic(&lpath).unwrap();

    let cfg = SwarmRunConfig {
        ledger_path: lpath.clone(),
        runner: RunnerKind::Cmd("sleep 10".into()),
        fixed_slots: Some(1),
        circuit_breaker_turns: 8,
        circuit_breaker_secs: 1,
        ticket_timeout_secs: 15,
    };
    let out = run_swarm(cfg).await.unwrap();
    assert_eq!(out.tickets[0].status, TicketStatus::Escalated);
    assert!(out.tickets[0]
        .last_error
        .as_deref()
        .unwrap_or("")
        .contains("NEEDS_TIGHTER_BLUEPRINT"));
}

#[tokio::test]
async fn end_to_end_mock_runner_work_stealing_5_tickets_into_trunk() {
    let repo = init_test_repo();
    for i in 1..=5 {
        fs::write(repo.path().join(format!("b{i}.md")), format!("Create f{i}.txt")).unwrap();
    }
    let lpath = ledger_path(repo.path(), "e2e-5");
    let mut ledger = SwarmLedger {
        schema_version: 2,
        run_id: "e2e-5".into(),
        repo_root: repo.path().to_string_lossy().into_owned(),
        target_branch: "main".into(),
        base_commit: "HEAD".into(),
        router_url: "http://127.0.0.1:49999".into(),
        pool: "local-coder".into(),
        review_pool: "local-review".into(),
        created_at: now_iso(),
        updated_at: now_iso(),
        tickets: vec![
            make_ticket("t1", "b1.md", vec!["f1.txt"], vec![], 5),
            make_ticket("t2", "b2.md", vec!["f2.txt"], vec![], 4),
            make_ticket("t3", "b3.md", vec!["f3.txt"], vec!["t1"], 3),
            make_ticket("t4", "b4.md", vec!["f4.txt"], vec![], 2),
            make_ticket("t5", "b5.md", vec!["f5.txt"], vec!["t3"], 1),
        ],
        events: Vec::new(),
    };
    ledger.save_atomic(&lpath).unwrap();

    let cfg = SwarmRunConfig {
        ledger_path: lpath.clone(),
        runner: RunnerKind::Cmd(
            "echo \"ok\" > \"$CUTTLE_OWNED_FILES\" && git add \"$CUTTLE_OWNED_FILES\" && git commit -m \"$CUTTLE_TICKET_ID\"".into(),
        ),
        fixed_slots: Some(3),
        circuit_breaker_turns: 8,
        circuit_breaker_secs: 30,
        ticket_timeout_secs: 60,
    };
    let out = run_swarm(cfg).await.unwrap();
    assert!(
        out.tickets.iter().all(|t| t.status == TicketStatus::Merged),
        "tickets: {:#?}",
        out.tickets
    );
    for i in 1..=5 {
        assert!(repo.path().join(format!("f{i}.txt")).exists());
    }
    let _ = with_locked_ledger(&lpath, |_| Ok(()));
}
