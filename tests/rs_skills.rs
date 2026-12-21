//! The agent contract: skills and the install prompt may only tell an agent to
//! run real `cuttle` commands, and must not teach it shell bypasses.

use clap::CommandFactory;
use cuttle::cli::Cli;
use cuttle::skills::{skill_names, INSTALL_PROMPT};
use regex::Regex;
use std::collections::HashMap;

fn command_tree() -> HashMap<String, Vec<String>> {
    let mut tree = HashMap::new();
    for cmd in Cli::command().get_subcommands() {
        let subs = cmd
            .get_subcommands()
            .map(|s| s.get_name().to_string())
            .collect();
        tree.insert(cmd.get_name().to_string(), subs);
    }
    tree
}

fn fenced_blocks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            match current.take() {
                Some(block) => out.push(block),
                None => current = Some(String::new()),
            }
            continue;
        }
        if let Some(block) = current.as_mut() {
            block.push_str(line);
            block.push('\n');
        }
    }
    out
}

fn backticked_spans(text: &str) -> Vec<String> {
    let re = Regex::new(r"`([^`\n]+)`").unwrap();
    re.captures_iter(text)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

/// Every textual fragment an agent might copy verbatim.
fn fragments(text: &str) -> Vec<String> {
    let mut out = fenced_blocks(text);
    out.extend(backticked_spans(text));
    out
}

fn unknown_commands(text: &str) -> Vec<String> {
    let tree = command_tree();
    let mut bad = Vec::new();
    for fragment in fragments(text) {
        for line in fragment.lines() {
            let line = line
                .trim()
                .trim_start_matches('$')
                .trim_start_matches('#')
                .trim();
            let Some(rest) = line.strip_prefix("cuttle ") else {
                continue;
            };
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            let Some(first) = tokens.first() else { continue };
            let first = first.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
            if first.is_empty() || !first.chars().next().unwrap().is_ascii_lowercase() {
                continue;
            }
            match tree.get(first) {
                None => bad.push(format!("unknown command: cuttle {first} ({line})")),
                Some(subs) if !subs.is_empty() => {
                    if let Some(second) = tokens.get(1) {
                        let second = second.trim_matches(|c: char| {
                            !c.is_ascii_alphanumeric() && c != '-'
                        });
                        let looks_like_sub = !second.is_empty()
                            && second.chars().next().unwrap().is_ascii_lowercase()
                            && !second.starts_with('-');
                        if looks_like_sub && !subs.iter().any(|s| s == second) {
                            bad.push(format!("unknown subcommand: cuttle {first} {second}"));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    bad
}

fn shell_bypasses(text: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let curl_line = Regex::new(r"(?m)^\s*\$?\s*curl\b").unwrap();
    let path_arg = Regex::new(r"cuttle\s+(doctor|validate|route|status|top)\s+\S+\.ya?ml").unwrap();
    for fragment in fragments(text) {
        if curl_line.is_match(&fragment) {
            bad.push(format!("curl command: {}", fragment.lines().next().unwrap_or("")));
        }
        for span in backticked_spans(&fragment) {
            if span.trim_start().starts_with("curl ") || span.trim() == "curl" {
                bad.push(format!("curl command: {span}"));
            }
        }
        if let Some(m) = path_arg.find(&fragment) {
            bad.push(format!("explicit cluster path: {}", m.as_str()));
        }
    }
    bad
}

fn all_agent_text() -> Vec<(String, String)> {
    let mut docs = vec![("install-prompt".to_string(), INSTALL_PROMPT.to_string())];
    for name in skill_names() {
        let path = format!(
            "{}/skills/{name}/SKILL.md",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {path}: {e}"));
        docs.push((name, text));
    }
    docs
}

#[test]
fn skills_and_prompt_only_reference_real_commands() {
    for (name, text) in all_agent_text() {
        let bad = unknown_commands(&text);
        assert!(bad.is_empty(), "{name} references commands that do not exist:\n{}", bad.join("\n"));
    }
}

#[test]
fn agent_contract_has_no_shell_bypasses() {
    for (name, text) in all_agent_text() {
        let bad = shell_bypasses(&text);
        assert!(bad.is_empty(), "{name} teaches a shell bypass:\n{}", bad.join("\n"));
    }
}

#[test]
fn setup_contract_does_not_make_the_user_create_directories() {
    for (name, text) in all_agent_text() {
        if name != "install-prompt" && name != "cuttle-setup" {
            continue;
        }
        assert!(
            !text.contains("mkdir"),
            "{name} still asks the user to create a directory"
        );
    }
}

#[test]
fn the_checker_flags_unknown_commands_curl_and_explicit_paths() {
    let synthetic = "```bash\ncuttle frobnicate --now\ncurl -s localhost:8099/state\ncuttle doctor cluster.yaml\n```";
    let unknown = unknown_commands(synthetic);
    assert!(unknown.iter().any(|m| m.contains("frobnicate")), "{unknown:?}");
    let bypass = shell_bypasses(synthetic);
    assert!(bypass.iter().any(|m| m.contains("curl")), "{bypass:?}");
    assert!(bypass.iter().any(|m| m.contains("cluster.yaml")), "{bypass:?}");
}

// --- issue-plan task 6: full skill trees install, not just SKILL.md --------

#[test]
fn cuttle_swarm_skill_is_embedded_with_references() {
    let dir = tempfile::tempdir().unwrap();
    cuttle::skills::install_skills(dir.path().to_str().unwrap()).unwrap();
    let audit = std::fs::read_to_string(dir.path().join("cuttle-swarm/references/readiness.md")).unwrap();
    for required in ["cuttle harness status", "cuttle skills list", "provider-qualified", "cuttle harness readiness check", "cuttle harness readiness record", "cuttle harness readiness invalidate", "cuttle doctor", "cuttle mode resolve"] {
        assert!(audit.contains(required), "missing {required}");
    }
    for client in ["codex exec", "pi-subagents", "opencode", "claude code"] {
        assert!(!audit.to_lowercase().contains(client), "{client}");
    }
    for skill in ["cuttle-setup", "cuttle-admin", "cuttle-swarm", "cuttle-troubleshoot"] {
        let body = std::fs::read_to_string(dir.path().join(skill).join("SKILL.md")).unwrap();
        assert!(body.contains("references/readiness.md"), "{skill}");
    }
    assert!(cuttle::assets::SkillsAssets::get("cuttle-swarm/SKILL.md").is_some());
    assert!(cuttle::assets::SkillsAssets::get("cuttle-swarm/references/worker-brief.md").is_some());
    assert!(skill_names().contains(&"cuttle-swarm".to_string()));
}

#[test]
fn cuttle_dream_skill_is_embedded_with_references() {
    assert!(cuttle::assets::SkillsAssets::get("cuttle-dream/SKILL.md").is_some());
    assert!(cuttle::assets::SkillsAssets::get("cuttle-dream/references/schedule.md").is_some());
    assert!(skill_names().contains(&"cuttle-dream".to_string()));
}

#[test]
fn install_skills_writes_reference_files() {
    let dir = tempfile::TempDir::new().unwrap();
    let names = cuttle::skills::install_skills(dir.path().to_str().unwrap()).unwrap();
    assert!(names.contains(&"cuttle-swarm".to_string()));
    let ref_path = dir.path().join("cuttle-swarm/references/worker-brief.md");
    assert!(
        ref_path.exists(),
        "references must survive install: {}",
        ref_path.display()
    );
    assert!(dir.path().join("cuttle-swarm/SKILL.md").exists());
    assert!(names.contains(&"cuttle-dream".to_string()));
    assert!(dir.path().join("cuttle-dream/SKILL.md").exists());
    assert!(dir.path().join("cuttle-dream/references/schedule.md").exists());
}

#[test]
fn all_distributed_skills_and_references_are_portable() {
    use cuttle::assets::SkillsAssets;
    let specific = Regex::new(
        r"(?i)\b(pi|pi-subagents|codex|opencode|claude|cursor|windsurf|copilot|gemini|cuttle_swarm)\b|/Users/[^/]+/|/home/[^/]+/|--host\s+[a-zA-Z0-9_-]+\s+--backend",
    ).unwrap();
    assert!(!specific.is_match(INSTALL_PROMPT), "client or site-specific install prompt");
    for path in SkillsAssets::iter() {
        let file = SkillsAssets::get(&path).unwrap();
        let body = std::str::from_utf8(&file.data).unwrap();
        if let Some(found) = specific.find(body) {
            panic!("{path} contains client or site-specific guidance: {}", found.as_str());
        }
    }
}

#[test]
fn managed_queue_has_one_owner_and_a_job_acceptance_step() {
    let body=include_str!("../skills/cuttle-swarm/SKILL.md");
    for required in ["cuttle swarm advise","cuttle swarm accept","sole dispatcher","independent","original request"] {
        assert!(body.contains(required), "missing {required}");
    }
    assert!(!body.contains("every 2–3 minutes"));
    assert!(body.contains("force-delegate"));
    assert!(body.contains("must stay unchanged") && body.contains("diff against the original request"));
    assert!(body.contains("should_delegate") && body.contains("before readiness"));
    assert!(body.contains("no probes") && body.contains("complete the request directly"));
    assert!(!body.contains("Skip this extra step when the user explicitly requested delegation"));
    assert!(body.contains("exact answers for read-only tasks"));
    assert!(body.contains("expected final file digest"));
    assert!(body.contains("trusted reference") && body.contains("omit the file check"));
    let recovery = include_str!("../skills/cuttle-swarm/references/recovery.md");
    assert!(recovery.contains("preserve the correct files") && recovery.contains("block the affected tasks"));
    let brief = include_str!("../skills/cuttle-swarm/references/worker-brief.md");
    assert!(brief.contains("one edit") && brief.contains("coordinator checks"));
    assert!(!brief.contains("If WORKTREE is a path: commit"));
    assert!(!body.contains("continuously saturated"));
    assert!(include_str!("../skills/cuttle-dream/SKILL.md").contains("cuttle swarm history"));
}

#[test]
fn reconnect_troubleshooting_preserves_enrollment_and_verifies_capacity() {
    let asset = cuttle::assets::SkillsAssets::get("cuttle-troubleshoot/SKILL.md").unwrap();
    let text = String::from_utf8_lossy(&asset.data);
    for expected in ["controller probe", "cuttle netcheck --json", "cuttle mode capacity", "cuttle daemon install", "per-slot context"] {
        assert!(text.contains(expected), "missing {expected}");
    }
}
