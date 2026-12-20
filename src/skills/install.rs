use super::{
    skill_names,
    tree::{self, State},
    Client,
};
use crate::{cluster_edit::EditLock, harness::skill_clients as clients, proc};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

const SWARM: &str = "cuttle-swarm";
const DREAM: &str = "cuttle-dream";

#[derive(Default)]
pub struct Selection {
    pub clients: Vec<String>,
    pub dest: Option<PathBuf>,
    pub include_dream: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Install,
    Update,
    Link,
    Archive,
    Current,
    Conflict,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Entry {
    pub skill: String,
    pub path: PathBuf,
    pub action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<PathBuf>,
}

#[derive(Serialize)]
pub struct Plan {
    pub dry_run: bool,
    /// Whether the inspected installation already matched before applying.
    pub current: bool,
    pub clients: Vec<Client>,
    pub entries: Vec<Entry>,
    pub warnings: Vec<String>,
}

impl Plan {
    pub fn blocked(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.action == Action::Conflict)
    }

    fn add(
        &mut self,
        root: &Path,
        name: &str,
        archive: bool,
        source: Option<PathBuf>,
    ) -> Result<()> {
        let path = root.join(name);
        ensure!(
            !root.is_symlink(),
            "skill root is a link: {}",
            root.display()
        );
        let linked = source
            .as_ref()
            .is_some_and(|src| fs::read_link(&path).as_ref().ok() == Some(src));
        let state = if linked {
            State::Current
        } else {
            tree::inspect(&path, name).with_context(|| format!("checking {}", path.display()))?
        };
        let action = match state {
            State::Missing if archive => return Ok(()),
            State::Custom => Action::Conflict,
            _ if archive => Action::Archive,
            State::Current if linked || source.is_none() => Action::Current,
            _ if source.is_some() => Action::Link,
            State::Missing => Action::Install,
            _ => Action::Update,
        };
        self.current &= action == Action::Current;
        self.entries.push(Entry {
            skill: name.into(),
            path,
            action,
            source,
            backup: None,
        });
        Ok(())
    }
}

fn present(path: &Path) -> bool {
    path.exists() || path.is_symlink()
}

// Resolve existing ancestors too. A client home may be a symlink even
// before its skills directory exists.
fn physical_path(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    ensure!(
        !path
            .components()
            .any(|c| c == std::path::Component::ParentDir),
        "use a path without .. for {}",
        path.display()
    );
    let mut existing = path.as_path();
    while !existing.try_exists()? {
        ensure!(
            !existing.is_symlink(),
            "broken link: {}",
            existing.display()
        );
        existing = existing.parent().context("missing parent directory")?;
    }
    Ok(existing.canonicalize()?.join(path.strip_prefix(existing)?))
}

fn common_skills(include_dream: bool) -> impl Iterator<Item = String> {
    skill_names()
        .into_iter()
        .filter(move |s| s != SWARM && (s != DREAM || include_dream))
}

impl Selection {
    pub fn plan(&self) -> Result<Plan> {
        let home = proc::home_dir();
        let shared = home.join(".agents/skills");
        let known = clients::catalog(&home);
        let mut plan = Plan {
            dry_run: true,
            current: true,
            clients: vec![],
            entries: vec![],
            warnings: vec![],
        };
        // --dest is an explicit offline export. Preserve all bundled files
        // for an arbitrary staging directory, outside the discovery roots.
        if let Some(dest) = &self.dest {
            let dest = proc::expand_tilde(&dest.to_string_lossy());
            ensure!(!dest.as_os_str().is_empty(), "missing destination");
            let resolved = physical_path(&dest)?;
            for dir in clients::discovery_roots(&home, &known) {
                ensure!(
                    !resolved.starts_with(physical_path(&dir)?),
                    "use --client instead of --dest for a known skill directory"
                );
            }
            if self.clients.is_empty() {
                for name in skill_names() {
                    plan.add(&dest, &name, false, None)?;
                }
                plan.warnings
                    .push("Full bundle export. No client compatibility filtering.".into());
            } else {
                ensure!(
                    self.clients == ["shared"],
                    "only --client shared can be combined with --dest"
                );
                ensure!(
                    !present(&dest.join(SWARM))
                        && (self.include_dream || !present(&dest.join(DREAM))),
                    "export to a fresh directory to avoid retaining unselected skills"
                );
                for name in common_skills(self.include_dream) {
                    plan.add(&dest, &name, false, None)?;
                }
            }
            ensure!(
                !plan.entries.iter().any(|e| e.action == Action::Update),
                "export to a fresh directory to preserve the previous bundle"
            );
            return Ok(plan);
        }
        plan.clients = clients::select(&home, &self.clients)?;
        let workers: BTreeSet<_> = plan
            .clients
            .iter()
            .filter_map(|c| c.swarm_directory.clone())
            .collect();
        let roots: BTreeSet<_> = plan.clients.iter().map(|c| c.directory.clone()).collect();
        let use_shared = roots.contains(&shared);
        let linked: BTreeSet<_> = plan
            .clients
            .iter()
            .filter(|c| c.can_link())
            .map(|c| c.directory.clone())
            .collect();
        let mut private = if use_shared {
            clients::legacy_roots(&home, &plan.clients)
        } else {
            vec![]
        };
        private.retain(|dir| !roots.contains(dir));
        let mut paths = BTreeSet::new();
        for root in roots.iter().chain(&private) {
            ensure!(
                root.is_absolute() && paths.insert(physical_path(root)?),
                "overlapping or relative client directory: {}",
                root.display()
            );
        }
        let include_dream = self.include_dream
            || roots
                .iter()
                .chain(&private)
                .any(|root| present(&root.join(DREAM)));
        if include_dream {
            plan.warnings.push(
                "Dream requires a verified named local model. No schedule is installed.".into(),
            );
        }
        // A private worker skill must never be visible to a shared reader,
        // even when a custom home points into another client's directory.
        for worker in &workers {
            let resolved = physical_path(worker)?;
            let readers: Vec<_> = known
                .iter()
                .filter(|c| c.swarm_directory.as_ref() != Some(worker))
                .cloned()
                .collect();
            for other in clients::discovery_roots(&home, &readers) {
                ensure!(
                    !resolved.starts_with(physical_path(&other)?),
                    "worker skill directory overlaps another client: {}",
                    worker.display()
                );
            }
            plan.add(worker, SWARM, false, None)?;
        }
        plan.warnings.extend(
            plan.clients
                .iter()
                .filter_map(Client::prerequisite)
                .map(str::to_owned),
        );
        for root in &roots {
            for name in common_skills(include_dream) {
                let target = shared.join(&name);
                let link = if cfg!(unix)
                    && linked.contains(root)
                    && root != &shared
                    && (use_shared
                        || (fs::read_link(root.join(&name)).ok().as_ref() == Some(&target)
                            && tree::inspect(&target, &name)? == State::Current))
                {
                    Some(target)
                } else {
                    None
                };
                plan.add(root, &name, false, link)?;
            }
            // Preserve an existing worker installation during targeted updates.
            if root == &shared && present(&root.join(SWARM)) {
                for client in known.iter().filter(|c| c.detected) {
                    if let Some(dir) = &client.swarm_directory {
                        ensure!(workers.contains(dir) || dir.join(SWARM).join("SKILL.md").is_file(),
                            "shared Swarm is still used by {}. Run cuttle skills install without --client to migrate both together",client.client);
                    }
                }
            }
            plan.add(root, SWARM, true, None)?;
        }
        // Older releases mirrored complete bundles into client-specific roots.
        // Only retire a copy if we install its replacement or explicitly exclude it.
        for dir in private {
            for name in skill_names() {
                if workers.contains(&dir) && name == SWARM {
                    continue;
                }
                plan.add(&dir, &name, true, None)?;
            }
        }
        plan.entries.sort_by_key(|e| match e.action {
            Action::Link => 1,
            Action::Archive => 2,
            _ => 0,
        });
        Ok(plan)
    }

    pub fn run(&self, dry_run: bool) -> Result<Plan> {
        let mut plan = self.plan()?;
        plan.dry_run = dry_run;
        if dry_run || plan.blocked() || plan.current {
            return Ok(plan);
        }
        let config = proc::home_dir().join(".cuttle");
        let _lock = if self.dest.is_none() {
            fs::create_dir_all(&config)?;
            Some(EditLock::acquire(&config.join("skills"))?)
        } else {
            None
        };
        ensure!(
            self.plan()?.entries == plan.entries,
            "skill installation changed. Preview again"
        );
        for entry in &mut plan.entries {
            entry.apply(&config.join("backups/skills"))?;
        }
        Ok(plan)
    }
}

impl Entry {
    fn apply(&mut self, backups: &Path) -> Result<()> {
        if self.action == Action::Current {
            return Ok(());
        }
        ensure!(
            self.action != Action::Conflict,
            "unrecognized skill {}",
            self.path.display()
        );
        let root = self.path.parent().context("missing skill root")?;
        fs::create_dir_all(root)?;
        ensure!(!root.is_symlink(), "skill root changed: {}", root.display());
        let stage = tempfile::Builder::new()
            .prefix(".cuttle-stage-")
            .tempdir_in(root)?;
        let next = stage.path().join(&self.skill);
        if self.action != Action::Archive {
            if let Some(source) = &self.source {
                ensure!(
                    source.join("SKILL.md").is_file(),
                    "missing shared skill {}",
                    source.display()
                );
                #[cfg(unix)]
                std::os::unix::fs::symlink(source, &next)?;
                #[cfg(not(unix))]
                anyhow::bail!("skill links unsupported on this platform");
            } else {
                tree::write(&next, &tree::embedded(&self.skill)?)?;
            }
        }
        if present(&self.path) {
            ensure!(
                matches!(
                    tree::inspect(&self.path, &self.skill)?,
                    State::Current | State::Older
                ),
                "preserving changed skill {}",
                self.path.display()
            );
            fs::create_dir_all(backups)?;
            let backup = tempfile::Builder::new()
                .prefix("previous-")
                .tempdir_in(backups)?
                .keep()
                .join(&self.skill);
            fs::rename(&self.path, &backup)
                .with_context(|| format!("backing up {}", self.path.display()))?;
            self.backup = Some(backup);
        }
        if self.action != Action::Archive {
            if let Err(err) = fs::rename(&next, &self.path) {
                if let Some(previous) = &self.backup {
                    fs::rename(previous, &self.path)
                        .with_context(|| format!("recover original from {}", previous.display()))?;
                }
                return Err(err.into());
            }
        }
        Ok(())
    }
}
