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
fn swarm_planner_is_the_harness_session_not_a_probed_cloud_model() {
    let root = format!("{}/skills/cuttle-swarm", env!("CARGO_MANIFEST_DIR"));
    let mut docs = Vec::new();
    collect_markdown(std::path::Path::new(&root), &mut docs);

    for (path, text) in &docs {
        assert!(
            !text.contains("ping -c"),
            "{path} still runs a Phase 0 ping gate"
        );
        assert!(
            !text.contains("WAN"),
            "{path} still gates the planner on WAN"
        );
        assert!(
            !text.contains("Gate the cloud planner"),
            "{path} still gates a cloud planner"
        );
        assert!(
            !text.contains("strongest cloud model"),
            "{path} still selects a cloud planner from the cluster"
        );
        assert!(
            !text.contains("strongest planner/orchestrator"),
            "{path} still tells the coordinator to switch models"
        );
        assert!(
            !text.contains("provider-qualified"),
            "{path} still binds the planner to a provider model"
        );
    }

    let skill = doc_named(&docs, "SKILL.md");
    for sentence in [
        "The current harness session is always the coordinator and the planner.",
        "Never try to select or bind a cloud planner from `cuttle model list`.",
        "Never fail or block because no cloud model is configured in Cuttle.",
        "only used to bind local workers (scout, authors, reviewer) from the Cuttle cluster.",
        "Full mode and light mode (`/delegate`) record the coordinator/planner as the active harness session",
        "unless the user explicitly sets a `planner` override in `~/.cuttle/swarm-roles.json`.",
    ] {
        assert!(skill.contains(sentence), "SKILL.md missing: {sentence}");
    }

    let run_state = doc_named(&docs, "run-state.md");
    for sentence in [
        "The coordinator/planner is the active harness session unless the user explicitly sets a `planner` override in `~/.cuttle/swarm-roles.json`.",
        "There is no cloud-model requirement for the coordinator.",
        "Do not rebind the coordinator from `cuttle model list`.",
    ] {
        assert!(
            run_state.contains(sentence),
            "run-state.md missing: {sentence}"
        );
    }
}

fn collect_markdown(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_markdown(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            out.push((path.display().to_string(), text));
        }
    }
}

fn doc_named<'a>(docs: &'a [(String, String)], name: &str) -> &'a str {
    docs.iter()
        .find(|(path, _)| path.ends_with(name))
        .unwrap_or_else(|| panic!("missing {name}"))
        .1
        .as_str()
}

#[test]
fn cuttle_swarm_skill_is_embedded_with_references() {
    assert!(cuttle::assets::SkillsAssets::get("cuttle-swarm/SKILL.md").is_some());
    assert!(cuttle::assets::SkillsAssets::get("cuttle-swarm/references/grill-spec.md").is_some());
    assert!(cuttle::assets::SkillsAssets::get("cuttle-swarm/references/strict-review.md").is_some());
    assert!(cuttle::assets::SkillsAssets::get("cuttle-swarm/references/worker-briefs.md").is_some());
    assert!(cuttle::assets::SkillsAssets::get("cuttle-swarm/references/run-state.md").is_some());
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
    let ref_path = dir.path().join("cuttle-swarm/references/strict-review.md");
    assert!(
        ref_path.exists(),
        "references must survive install: {}",
        ref_path.display()
    );
    assert!(dir.path().join("cuttle-swarm/SKILL.md").exists());
    assert!(dir.path().join("cuttle-swarm/references/run-state.md").exists());
    assert!(names.contains(&"cuttle-dream".to_string()));
    assert!(dir.path().join("cuttle-dream/SKILL.md").exists());
    assert!(dir.path().join("cuttle-dream/references/schedule.md").exists());
}
