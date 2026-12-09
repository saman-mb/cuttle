use anyhow::Result;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::assets::SkillsAssets;
use crate::proc;

pub const INSTALL_PROMPT: &str = "\
Install and set up cuttle (a local LLM cluster control plane) on this machine.

Read these skill files from the cuttle repo first — they contain the exact
procedures and the rules:
  - skills/cuttle-setup/SKILL.md        (install, first run, adding machines)
  - skills/cuttle-admin/SKILL.md        (day-2 operations)
  - skills/cuttle-troubleshoot/SKILL.md (diagnosis, recovery)

The rules, which override convenience:
1. Use the cuttle CLI. Do not curl the gateway or controller, and do not
   hand-edit cluster.yaml as a first move — every step has a command.
2. Adopt, never clobber: `cuttle probe` lists the engines already running;
   connect to them. Never reinstall, reconfigure, or kill an engine, and never
   edit user-owned configs without showing the change and getting a yes.
3. Every config write goes through cuttle (validate, backup, apply).
4. Never work around a safety refusal (409 busy, memory ceiling, context too
   long). Report it instead.
5. Re-running any command must be safe.

Change the cluster with the authoring commands (`cuttle host add`,
`cuttle model add`, `cuttle tier add`) and `cuttle apply` — do not hand-edit
cluster.yaml. Removing a model prunes its tiers and fallbacks.

Steps:
1. Install the bundled skills and read `cuttle-setup` before acting:
   `cuttle skills install` (if the binary is already present). Then ensure
   `cuttle` and `litellm` are on PATH — prefer the checksum-verified bootstrap
   installer from https://github.com/saman-mb/cuttle/releases/latest/download/install.sh
   (inspect it, then run `sh install.sh`; on a worker add `--code <CODE>`),
   or `cargo install cuttle-local-llm --root ~/.local`.
2. Run `cuttle up --init` on the coordinator and review what it created with
   the user.
3. If adding another machine, run `cuttle node add` on the coordinator, then
   `cuttle join <code>` on the worker — no IP typing needed. `join` installs
   and starts the agent service automatically and waits until it is live; do
   not run `cuttle agent service install` afterward, and never report success
   unless `worker ready` appeared. Use `cuttle netcheck` if machines cannot
   reach each other. Run `cuttle status` and `cuttle top` from a worker to
   confirm the fleet is visible.
4. Run `cuttle harness install` to wire detected coding harnesses (Claude Code,
   Codex, OpenCode, and Pi) idempotently with automatic backups and gateway
   verification.
5. Verify with `cuttle doctor`, `cuttle status`, and one real completion with
   `model: \"auto\"` through the gateway — from a harness or `cuttle gateway` in
   the browser. Read the `x-served-model` header back and name the model that
   actually answered.

Finish with an auditable report: what was detected, adopted, created, and
changed. If anything is missing (an engine, a key, a decision), say so and
stop — do not invent.
";

pub fn skill_names() -> Vec<String> {
    let mut names = BTreeSet::new();
    for file in SkillsAssets::iter() {
        let s = file.as_ref();
        if let Some((dir, rest)) = s.split_once('/') {
            if rest == "SKILL.md" {
                names.insert(dir.to_string());
            }
        }
    }
    names.into_iter().collect()
}

pub fn install_skills(dest: &str) -> Result<Vec<String>> {
    let target = proc::expand_tilde(dest);
    fs::create_dir_all(&target)?;
    let mut installed = Vec::new();
    // Write every embedded file under skills/, preserving relative paths, so
    // reference docs and scripts survive install (not just SKILL.md).
    for path in <SkillsAssets as rust_embed::RustEmbed>::iter() {
        let rel = path.as_ref();
        let Some((name, _)) = rel.split_once('/') else {
            continue;
        };
        let Some(file) = SkillsAssets::get(rel) else {
            continue;
        };
        let out_path = target.join(rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&out_path, file.data.as_ref())?;
        if !installed.iter().any(|n: &String| n == name) {
            installed.push(name.to_string());
        }
    }
    installed.sort();
    Ok(installed)
}

pub fn default_dests() -> Vec<String> {
    let home = proc::home_dir();
    let candidates = [
        home.join(".claude").join("skills"),
        home.join(".config").join("opencode").join("skills"),
        home.join(".agents").join("skills"),
    ];
    candidates
        .into_iter()
        .filter(|c| c.parent().is_some_and(|p| p.exists()))
        .map(|c| c.to_string_lossy().into_owned())
        .collect()
}

pub fn write_prompt(path: impl AsRef<Path>) -> Result<PathBuf> {
    let p = path.as_ref();
    fs::write(p, INSTALL_PROMPT)?;
    Ok(p.to_path_buf())
}
