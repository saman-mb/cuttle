use anyhow::{anyhow, Result};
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
1. Adopt, never clobber: if inference engines are already running
   (`cuttle probe` finds them), connect to them. Never reinstall,
   reconfigure, or kill a running engine, and never edit user-owned configs
   without showing the change and getting a yes.
2. Every config write goes through cuttle (validate → backup → reload).
3. Never work around a safety refusal (409 busy, memory ceiling). Report it.
4. Re-running any command must be safe.

Steps: ensure `cuttle` is installed (native binary via `cargo install --path .`
or release binary) and `litellm` is on PATH (`uv tool install 'litellm[proxy]'`),
run `cuttle up --init`, review cluster.yaml with the user, then verify:
`cuttle status`, `cuttle doctor cluster.yaml`, and one real completion via
`model: \"auto\"` — read the `x-served-model` header back.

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
    for name in skill_names() {
        let asset_path = format!("{name}/SKILL.md");
        let file = SkillsAssets::get(&asset_path)
            .ok_or_else(|| anyhow!("missing skill asset {asset_path}"))?;
        let out_dir = target.join(&name);
        fs::create_dir_all(&out_dir)?;
        fs::write(out_dir.join("SKILL.md"), file.data.as_ref())?;
        installed.push(name);
    }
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
