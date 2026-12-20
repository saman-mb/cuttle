//! Exercise the published CLI in clean homes. Client discovery must never run a model.
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::tempdir;

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .args(args)
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("CUTTLE_NO_AUTO_INSTALL", "1")
        .env("PATH", home.join("empty-bin"))
        .output()
        .unwrap()
}

fn success(home: &Path, args: &[&str]) -> String {
    let result = run(home, args);
    assert!(result.status.success(), "{result:?}");
    String::from_utf8(result.stdout).unwrap()
}

fn names(base: &Path) -> Vec<String> {
    let mut dirs: Vec<_> = fs::read_dir(base)
        .unwrap()
        .flatten()
        .filter(|f| f.path().join("SKILL.md").is_file())
        .map(|f| f.file_name().into_string().unwrap())
        .collect();
    dirs.sort();
    dirs
}

const BASIC: [&str; 4] = [
    "cuttle-admin",
    "cuttle-benchmark",
    "cuttle-setup",
    "cuttle-troubleshoot",
];

#[test]
fn client_plans_are_read_only_and_do_not_promise_a_runtime() {
    let home = tempdir().unwrap();
    let home = home.path();
    let listing = success(home, &["skills", "clients", "--json"]);
    let clients: Value = serde_json::from_str(&listing).unwrap();
    for (client, support) in [
        ("pi", "managed"),
        ("codex", "unsupported"),
        ("claude", "unsupported"),
        ("opencode", "experimental"),
        ("copilot", "experimental"),
        ("droid", "experimental"),
        ("gemini", "unverified"),
        ("cursor", "unverified"),
    ] {
        let row = clients
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["client"] == client)
            .unwrap();
        assert_eq!(row["swarm"], support);
    }
    let preview = success(
        home,
        &[
            "skills",
            "install",
            "--client",
            "pi,codex,opencode",
            "--dry-run",
            "--json",
        ],
    );
    let report: Value = serde_json::from_str(&preview).unwrap();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["entries"].as_array().unwrap().len(), 5);
    assert!(preview.contains(".pi/agent/skills/cuttle-swarm"));
    assert!(!preview.contains(".agents/skills/cuttle-swarm"));
    success(home, &["skills", "status", "--client", "codex"]);
    assert!(!run(home, &["skills", "install", "--client", "typo"])
        .status
        .success());
    assert_eq!(fs::read_dir(home).unwrap().count(), 0);
}

#[test]
fn basic_clients_have_valid_references_and_no_worker_instructions() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let shared = h.join(".agents/skills");
    for client in [
        "codex",
        "opencode",
        "copilot",
        "droid",
        "gemini",
        "cursor",
        "vscode",
        "amp",
        "goose",
        "qwen-code",
        "zed",
    ] {
        success(h, &["skills", "install", "--client", client]);
        assert_eq!(names(&shared), BASIC);
    }
    assert!(!h.join(".pi").exists());
    let markdown_link = regex::Regex::new(r"\]\(([^):]+\.md)\)").unwrap();
    for skill in BASIC {
        let base = shared.join(skill);
        let text = fs::read_to_string(base.join("SKILL.md")).unwrap();
        for matched in markdown_link.captures_iter(&text) {
            assert!(base.join(&matched[1]).is_file(), "{skill}: {}", &matched[1]);
        }
    }
    success(
        h,
        &["skills", "install", "--client", "codex", "--include-dream"],
    );
    assert!(shared.join("cuttle-dream/references/schedule.md").is_file());
    assert!(!shared.join("cuttle-swarm").exists());
    let current = success(h, &["skills", "status", "--client", "codex", "--json"]);
    assert_eq!(
        serde_json::from_str::<Value>(&current).unwrap()["current"],
        true
    );
}

#[test]
fn native_clients_and_mixed_installs_get_exactly_one_copy_per_search_path() {
    for (client, dir) in [
        ("claude-code", ".claude"),
        ("cline", ".cline"),
        ("hermes", ".hermes"),
    ] {
        let tmp = tempdir().unwrap();
        let h = tmp.path();
        success(h, &["skills", "install", "--client", client]);
        assert_eq!(names(&h.join(dir).join("skills")), BASIC);
        assert!(!h.join(".agents").exists());
    }
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    fs::create_dir_all(h.join(".pi/agent")).unwrap();
    fs::create_dir_all(h.join(".claude")).unwrap();
    success(h, &["skills", "install"]);
    assert_eq!(names(&h.join(".pi/agent/skills")), ["cuttle-swarm"]);
    assert_eq!(names(&h.join(".agents/skills")), BASIC);
    assert_eq!(names(&h.join(".claude/skills")), BASIC);
    #[cfg(unix)]
    assert_eq!(
        fs::canonicalize(h.join(".claude/skills/cuttle-setup")).unwrap(),
        fs::canonicalize(h.join(".agents/skills/cuttle-setup")).unwrap()
    );
    let report = success(h, &["skills", "install", "--json"]);
    assert_eq!(
        serde_json::from_str::<Value>(&report).unwrap()["current"],
        true
    );
}

#[test]
fn old_full_bundle_migrates_once_and_preserves_unrecognized_content() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let shared = h.join(".agents/skills");
    let pi = h.join(".pi/agent/skills");
    for root in [&shared, &pi] {
        cuttle::skills::install_skills(root.to_str().unwrap()).unwrap();
    }
    fs::create_dir_all(pi.join("other")).unwrap();
    fs::write(pi.join("other/SKILL.md"), "unrelated").unwrap();
    success(h, &["skills", "install", "--dry-run"]);
    assert!(shared.join("cuttle-swarm/SKILL.md").is_file());
    success(h, &["skills", "install"]);
    assert!(!shared.join("cuttle-swarm/SKILL.md").exists());
    assert!(pi.join("cuttle-swarm/references/worker-brief.md").is_file());
    assert_eq!(names(&pi), ["cuttle-swarm", "other"]);
    assert!(shared.join("cuttle-dream/SKILL.md").exists());
    assert!(h.join(".cuttle/backups/skills").is_dir());
    let settings = pi.join("cuttle-setup");
    fs::create_dir_all(&settings).unwrap();
    fs::write(settings.join("SKILL.md"), "private").unwrap();
    let out = run(h, &["skills", "install"]);
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(settings.join("SKILL.md")).unwrap(),
        "private"
    );
}

#[test]
fn unsafe_or_custom_files_block_writes_even_when_a_previous_install_exists() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let swarm = h.join(".agents/skills/cuttle-swarm");
    cuttle::skills::install_skills(swarm.parent().unwrap().to_str().unwrap()).unwrap();
    fs::write(swarm.join("references/worker-brief.md"), "my edits").unwrap();
    let out = run(h, &["skills", "install", "--client", "pi"]);
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(swarm.join("references/worker-brief.md")).unwrap(),
        "my edits"
    );
    assert!(!h.join(".pi").exists());
    #[cfg(unix)]
    {
        let tmp = tempdir().unwrap();
        let h = tmp.path();
        let root = h.join(".agents/skills/cuttle-setup");
        fs::create_dir_all(&root).unwrap();
        let target = h.join("local-file");
        fs::write(&target, "leave me").unwrap();
        std::os::unix::fs::symlink(&target, root.join("SKILL.md")).unwrap();
        assert!(!run(h, &["skills", "install"]).status.success());
        assert_eq!(fs::read_to_string(target).unwrap(), "leave me");
        assert!(!root.parent().unwrap().join("cuttle-admin").exists());
    }
}

#[test]
fn dream_does_not_depend_on_the_maintainers_repository_layout() {
    let text = include_str!("../skills/cuttle-dream/SKILL.md");
    assert!(text.contains("cuttle swarm history"));
    assert!(text.contains("project") && text.contains("proposal"));
    for bad in [
        ".agents/wiki/",
        "hard cap of 30",
        ".git/info/exclude",
        ".agents/worktrees/",
    ] {
        assert!(
            !text.contains(bad),
            "unexpected repository assumption {bad}"
        );
    }
}

#[test]
fn custom_client_homes_apply_to_installation_and_duplicate_detection() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let private = h.join("clients");
    let legacy = private.join("code/skills");
    cuttle::skills::install_skills(legacy.to_str().unwrap()).unwrap();
    let agent = private.join("agent");
    fs::create_dir_all(&agent).unwrap();
    fs::create_dir_all(private.join("other")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .args(["skills", "install"])
        .current_dir(h)
        .env_clear()
        .env("HOME", h)
        .env("PI_CODING_AGENT_DIR", &agent)
        .env("CLAUDE_CONFIG_DIR", private.join("other"))
        .env("CODEX_HOME", private.join("code"))
        .env("CUTTLE_NO_AUTO_INSTALL", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(names(&agent.join("skills")), ["cuttle-swarm"]);
    assert!(private.join("other/skills/cuttle-admin/SKILL.md").is_file());
    assert!(!legacy.join("cuttle-swarm").exists());
    assert!(!legacy.join("cuttle-setup").exists());
    assert!(h.join(".agents/skills/cuttle-dream/SKILL.md").is_file());
    for dir in [".pi", ".codex", ".claude"] {
        assert!(!h.join(dir).exists());
    }
}

#[test]
fn exports_cannot_bypass_managed_roots_and_can_filter_unknown_clients() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    for dest in [
        "~/.agents/skills",
        "./.agents/skills",
        ".pi/agent/skills",
        ".codex/skills",
        ".config/opencode/skills",
        "./.claude/skills",
    ] {
        assert!(
            !run(h, &["skills", "install", "--dest", dest])
                .status
                .success(),
            "{dest}"
        );
    }
    assert!(!run(
        h,
        &["skills", "install", "--dest", "other", "--client", "pi"]
    )
    .status
    .success());
    assert_eq!(fs::read_dir(h).unwrap().count(), 0);
    success(
        h,
        &["skills", "install", "--dest", "other", "--client", "shared"],
    );
    assert_eq!(names(&h.join("other")), BASIC);
    assert!(!h.join(".cuttle").exists());
    assert!(!h.join(".agents").exists());
}

#[test]
#[cfg(unix)]
fn discovery_aliases_cannot_expose_swarm_to_another_client() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    fs::create_dir_all(h.join(".agents")).unwrap();
    fs::create_dir_all(h.join(".pi")).unwrap();
    std::os::unix::fs::symlink(h.join(".agents"), h.join(".pi/agent")).unwrap();
    assert!(!run(h, &["skills", "install"]).status.success());
    assert!(
        !run(h, &["skills", "install", "--dest", ".pi/agent/skills"])
            .status
            .success()
    );
    assert!(!h.join(".agents/skills").exists());
}

#[test]
fn a_team_prompt_file_is_independent_of_personal_skill_installation() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    success(h, &["install-prompt", "--out", "instructions.md"]);
    assert!(h.join("instructions.md").is_file());
    assert_eq!(fs::read_dir(h).unwrap().count(), 1);
}

#[test]
fn a_filtered_export_must_not_keep_a_previously_staged_worker() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    success(h, &["skills", "install", "--dest", "bundle"]);
    let out = run(
        h,
        &[
            "skills", "install", "--client", "shared", "--dest", "bundle",
        ],
    );
    assert!(!out.status.success());
    assert!(h.join("bundle/cuttle-swarm/SKILL.md").is_file());
}

#[test]
#[cfg(unix)]
fn native_only_status_must_not_treat_a_dangling_shared_link_as_current() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    success(h, &["skills", "install", "--client", "codex,claude"]);
    fs::rename(h.join(".agents/skills"), h.join("saved")).unwrap();
    let out = run(h, &["skills", "status", "--client", "claude", "--json"]);
    assert!(!out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["current"],
        false
    );
    success(h, &["skills", "install", "--client", "codex,claude"]);
    assert_eq!(names(&h.join(".claude/skills")), BASIC);
}

#[test]
fn catalog_distinguishes_known_shared_readers_and_gateway_adapters() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let output = success(h, &["skills", "clients", "--json"]);
    let catalog: Value = serde_json::from_str(&output).unwrap();
    let rows = catalog.as_array().unwrap();
    for name in [
        "amp", "augment", "crush", "kimi", "warp", "openclaw", "goose", "zed", "grok", "kiro",
    ] {
        let row = rows.iter().find(|r| r["client"] == name).unwrap();
        assert_eq!(row["directory"], h.join(".agents/skills").to_str().unwrap());
        assert_eq!(row["gateway_adapter"], false);
        assert_eq!(row["swarm"], "unverified");
    }
    assert_eq!(
        rows.iter()
            .filter(|row| row["gateway_adapter"] == true)
            .count(),
        4
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row["swarm_directory"].is_string())
            .count(),
        1
    );
    assert_eq!(fs::read_dir(h).unwrap().count(), 0);
}

#[test]
fn only_the_intended_client_can_see_a_worker_even_with_a_custom_home() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let output = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .args(["skills", "install", "--client", "pi"])
        .current_dir(h)
        .env_clear()
        .env("HOME", h)
        .env("PI_CODING_AGENT_DIR", h.join(".codex"))
        .env("CUTTLE_NO_AUTO_INSTALL", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(fs::read_dir(h).unwrap().count(), 0);
}

#[test]
fn a_targeted_update_will_not_orphan_another_clients_worker() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let shared = h.join(".agents/skills");
    cuttle::skills::install_skills(shared.to_str().unwrap()).unwrap();
    fs::create_dir_all(h.join(".pi/agent")).unwrap();
    let update = run(h, &["skills", "install", "--client", "codex"]);
    assert!(!update.status.success());
    assert!(shared.join("cuttle-swarm/SKILL.md").exists());
    assert!(!h.join(".cuttle/backups").exists());
    success(h, &["skills", "install"]);
    assert!(h.join(".pi/agent/skills/cuttle-swarm/SKILL.md").is_file());
    assert!(!shared.join("cuttle-swarm").exists());
}
