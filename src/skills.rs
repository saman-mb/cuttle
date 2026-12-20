mod install;
mod legacy;
mod tree;

pub use crate::harness::skill_clients::{catalog, Client, Swarm};
use anyhow::{ensure, Result};
pub use install::{Action, Plan, Selection};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::assets::SkillsAssets;

pub const INSTALL_PROMPT: &str = r#"Set up Cuttle on my home machines. Start with the one I can use now.
Use the installed cuttle-setup skill. If needed, run `cuttle skills install`
and read cuttle-setup/SKILL.md from the printed destination.

Check whether this is a worker first. On the coordinator run
`cuttle setup --dry-run --json`. Explain the selected machine, existing
models and any download or login service. Get approval before applying
the same plan with `cuttle setup --yes`. Keep existing configuration.
Record disconnected machines with `cuttle node plan NAME`. When each
is powered on and connected to the home network, use
`cuttle node add --name NAME` and follow the fresh join instructions
on that worker. Keep codes and keys private. Preview
`cuttle setup --dry-run --host NAME` on the coordinator after pairing.
Use `cuttle status` and `cuttle verify --json` to check readiness.
Report the actual x-served-model and host. Distinguish pending machines,
failed checks and active serving. Offer `cuttle connect` for coding
clients after showing the preview. Never bypass a busy or memory guard.
"#;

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

/// Export the entire bundle to a custom staging directory. The CLI uses
/// client selection for active discovery locations.
pub fn install_skills(dest: &str) -> Result<Vec<String>> {
    let plan = Selection {
        dest: Some(dest.into()),
        ..Default::default()
    }
    .run(false)?;
    ensure!(!plan.blocked(), "destination contains customized skills");
    Ok(plan.entries.into_iter().map(|entry| entry.skill).collect())
}

pub fn write_prompt(path: impl AsRef<Path>) -> Result<PathBuf> {
    let p = path.as_ref();
    fs::write(p, INSTALL_PROMPT)?;
    Ok(p.to_path_buf())
}
