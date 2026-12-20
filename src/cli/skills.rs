use crate::skills::{catalog, skill_names, Action, Selection};
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args, Default)]
pub struct Options {
    /// Target one or more client IDs instead of auto-detection. See skills clients
    #[arg(long = "client", value_delimiter = ',')]
    clients: Vec<String>,
    /// Add the optional local history review skill. Existing installations keep it
    #[arg(long)]
    include_dream: bool,
    /// Print machine-readable output
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
pub enum SkillsCmd {
    /// Show all bundled skills, including optional ones
    List,
    /// Show supported discovery paths and separate gateway and managed Swarm capabilities
    Clients {
        #[arg(long)]
        json: bool,
    },
    /// Inspect current files and pending changes without modifying them
    Status(Options),
    /// Install compatible skills and migrate recognized older copies
    Install {
        #[command(flatten)]
        options: Options,
        /// Export the entire bundle outside client directories. Use --client shared for just common skills
        #[arg(long)]
        dest: Option<PathBuf>,
        /// Preview the installation without writing any files
        #[arg(long)]
        dry_run: bool,
    },
}

pub(super) fn run(cmd: SkillsCmd) -> i32 {
    match cmd {
        SkillsCmd::List => {
            for name in skill_names() {
                let purpose = match name.as_str() {
                    "cuttle-swarm" => "managed worker clients only",
                    "cuttle-dream" => "optional local history review",
                    _ => "common",
                };
                println!("  {name:<22} {purpose}");
            }
            0
        }
        SkillsCmd::Clients { json } => {
            let clients = catalog(&crate::proc::home_dir());
            if json {
                println!("{}", serde_json::json!(clients));
            } else {
                println!(
                    "{:<15} {:<10} {:<9} {:<14} DIRECTORY",
                    "CLIENT", "DETECTED", "GATEWAY", "SWARM"
                );
                for c in clients {
                    println!(
                        "{:<15} {:<10} {:<9} {:<14} {}",
                        c.client,
                        c.detected,
                        c.gateway_adapter,
                        format!("{:?}", c.swarm).to_ascii_lowercase(),
                        c.directory.display()
                    );
                    if let Some(path) = c.swarm_directory {
                        println!("  Worker skill only in {}", path.display());
                    }
                }
                println!("Detection checks configuration directories only. Only managed clients receive Swarm.");
            }
            0
        }
        SkillsCmd::Status(options) => install(options, None, true),
        SkillsCmd::Install {
            options,
            dest,
            dry_run,
        } => install(options, dest, dry_run),
    }
}

pub(super) fn install_default() -> i32 {
    install(Options::default(), None, false)
}

fn install(options: Options, dest: Option<PathBuf>, dry_run: bool) -> i32 {
    let selection = Selection {
        clients: options.clients,
        dest,
        include_dream: options.include_dream,
    };
    let plan = match selection.run(dry_run) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("error: {err:#}");
            return 1;
        }
    };
    if options.json {
        println!("{}", serde_json::json!(plan));
    } else {
        if dry_run {
            println!("Preview only. No files changed.");
        }
        for entry in &plan.entries {
            let action = match entry.action {
                Action::Install => "install",
                Action::Update => "update",
                Action::Link => "link",
                Action::Archive => "archive",
                Action::Current => "current",
                Action::Conflict => "conflict",
            };
            println!("  {action:<10} {}", entry.path.display());
            if let Some(path) = &entry.source {
                println!("               from {}", path.display());
            }
            if let Some(path) = &entry.backup {
                println!("               saved {}", path.display());
            }
        }
        for warning in &plan.warnings {
            println!("  {warning}");
        }
        if !dry_run && !plan.blocked() && !plan.current && selection.dest.is_none() {
            println!("Refresh active clients and verify their skill lists.");
        }
    }
    if plan.blocked() {
        eprintln!("No files changed. Review custom or linked skill directories marked conflict and move them outside discovery paths before retrying.");
        return 1;
    }
    0
}
