//! Local skill discovery and gateway configuration are separate capabilities.
//! Keep these identifiers in sync with docs/harnesses/skills.md.
use crate::proc;
use anyhow::{bail, ensure, Result};
use serde::Serialize;
use std::{
    env,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Swarm {
    Managed,
    Experimental,
    Unsupported,
    Unverified,
}

#[derive(Clone, Debug, Serialize)]
pub struct Client {
    pub client: &'static str,
    pub directory: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swarm_directory: Option<PathBuf>,
    pub gateway_adapter: bool,
    pub swarm: Swarm,
    pub detected: bool,
}

// The shared root is useful even before a client is installed. A new client
// that reads this root needs no Cuttle adapter to discover the CLI skills.
const SHARED: &[&str] = &[
    "shared",
    "codex",
    "pi",
    "opencode",
    "copilot",
    "droid",
    "gemini",
    "cursor",
    "vscode",
    "amp",
    "augment",
    "crush",
    "kimi",
    "warp",
    "goose",
    "kilo",
    "kiro",
    "openclaw",
    "openhands",
    "qwen",
    "roo",
    "windsurf",
    "zed",
    "antigravity",
    "grok",
];

fn configured_dir(home: &Path, var: &str, default: &str) -> PathBuf {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(|v| proc::expand_tilde(&v.to_string_lossy()))
        .unwrap_or_else(|| home.join(default))
}

use super::pi::agent_dir as pi_dir;

impl Client {
    pub(crate) fn can_link(&self) -> bool {
        cfg!(unix) && self.client == "claude"
    }

    pub(crate) fn prerequisite(&self) -> Option<&'static str> {
        match self.client {
            "pi" => Some("Pi Swarm requires pi-subagents and cuttle harness install pi --local-workers. Check readiness in the client."),
            _ => None,
        }
    }
}

fn codex_dir(home: &Path) -> PathBuf {
    configured_dir(home, "CODEX_HOME", ".codex")
}

fn opencode_dir(home: &Path) -> PathBuf {
    configured_dir(home, "XDG_CONFIG_HOME", ".config").join("opencode")
}

pub fn catalog(home: &Path) -> Vec<Client> {
    let shared = home.join(".agents/skills");
    let mut clients = vec![];
    for &client in SHARED.iter().chain(&["claude", "cline", "hermes"]) {
        let directory = match client {
            "claude" => configured_dir(home, "CLAUDE_CONFIG_DIR", ".claude").join("skills"),
            "cline" => home.join(".cline/skills"),
            "hermes" => configured_dir(home, "HERMES_HOME", ".hermes").join("skills"),
            _ => shared.clone(),
        };
        // Discover only local directories. Never start a client, load credentials
        // or query a provider to decide whether to write a skill.
        let detected = match client {
            "shared" => false,
            "pi" => pi_dir(home).is_dir(),
            "codex" => codex_dir(home).is_dir(),
            "opencode" => opencode_dir(home).is_dir() || home.join(".opencode").is_dir(),
            "claude" | "cline" | "hermes" => directory.parent().is_some_and(Path::is_dir),
            "droid" => home.join(".factory").is_dir(),
            "amp" => home.join(".config/amp").is_dir(),
            "crush" => home.join(".config/crush").is_dir() || home.join(".crush").is_dir(),
            "vscode" => home.join(".vscode").is_dir(),
            "zed" => home.join(".config/zed").is_dir(),
            "antigravity" => home.join(".gemini/antigravity").is_dir(),
            "windsurf" => home.join(".windsurf").is_dir() || home.join(".config/devin").is_dir(),
            _ => home.join(format!(".{client}")).is_dir(),
        };
        let swarm = match client {
            "pi" => Swarm::Managed,
            "codex" | "claude" => Swarm::Unsupported,
            "opencode" | "copilot" | "droid" => Swarm::Experimental,
            _ => Swarm::Unverified,
        };
        clients.push(Client {
            client,
            directory,
            detected,
            swarm,
            swarm_directory: (swarm == Swarm::Managed).then(|| pi_dir(home).join("skills")),
            gateway_adapter: matches!(client, "pi" | "codex" | "claude" | "opencode"),
        });
    }
    clients
}

pub(crate) fn legacy_roots(home: &Path, selected: &[Client]) -> Vec<PathBuf> {
    selected
        .iter()
        .filter_map(|client| {
            let config = match client.client {
                "pi" => pi_dir(home),
                "codex" => codex_dir(home),
                "opencode" => opencode_dir(home),
                _ => return None,
            };
            Some(config.join("skills"))
        })
        .collect()
}

/// Include private, higher-precedence discovery paths even if the
/// installer uses shared discovery for that client. A worker or full
/// export written there could shadow the selected compatible set.
pub(crate) fn discovery_roots(home: &Path, clients: &[Client]) -> Vec<PathBuf> {
    let mut roots = legacy_roots(home, clients);
    roots.extend(clients.iter().map(|c| c.directory.clone()));
    for path in [
        ".codex",
        ".claude",
        ".config/opencode",
        ".copilot",
        ".factory",
        ".gemini",
        ".cursor",
        ".grok",
        ".config/agents",
        ".config/amp",
        ".augment",
        ".config/crush",
        ".kiro",
        ".kilo",
        ".kimi",
        ".openclaw",
        ".qwen",
        ".roo",
        ".warp",
        ".config/devin",
        ".gemini/config",
    ] {
        roots.push(home.join(path).join("skills"));
    }
    roots.sort();
    roots.dedup();
    roots
}

fn canonical(name: &str) -> &str {
    match name {
        "claude-code" => "claude",
        "github-copilot" | "copilot-cli" => "copilot",
        "gemini-cli" => "gemini",
        "factory" => "droid",
        "qwen-code" => "qwen",
        "kiro-cli" => "kiro",
        "kimi-code-cli" => "kimi",
        "devin" => "windsurf",
        "roo-code" => "roo",
        "hermes-agent" => "hermes",
        "antigravity-cli" => "antigravity",
        _ => name,
    }
}

pub(crate) fn select(home: &Path, names: &[String]) -> Result<Vec<Client>> {
    let mut all = catalog(home);
    if names.is_empty() {
        all.retain(|c| c.detected || c.client == "shared");
    } else {
        let ids: Vec<_> = names
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        for id in &ids {
            if !all.iter().any(|c| c.client == canonical(id)) {
                bail!("unknown skills client {id:?}. See cuttle skills clients or use --client shared for a client that reads the shared directory");
            }
        }
        all.retain(|c| ids.iter().any(|id| c.client == canonical(id)));
    }
    for c in &all {
        ensure!(
            c.directory.is_absolute(),
            "expected an absolute skills directory for {}",
            c.client
        );
    }
    Ok(all)
}
