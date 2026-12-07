use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::Duration;

use crate::agent::{join as agent_join, run_agent, save_slice};
use crate::controller::{build_config, run_server, Controller};
use crate::cluster_edit::{
    add_host, add_model, remove_model, set_host_hardware, set_local_only, set_tier, Change,
};
use crate::daemon::{
    cluster_ports, default_children, default_cluster_path, ensure_master_key, install_service,
    port_in_use, record_cluster_path, resolve_cluster_path, service_is_current, service_loaded,
    stop_service, uninstall_service, Daemon,
};
use crate::dashboard::run_dashboard_with_hook;
use crate::doctor::{print_report, run_doctor};
use crate::engines::{install_llama_cpp, supervised_command};
use crate::fit::{
    day1_tps_priors, host_spec_from_site, rank_engines, recommend_placement, suggest_initial_tier,
    EngineSelectionRequest, MeasuredSample, ModelTpsPrior, TpsPriorStatus,
    DEFAULT_MIN_MEASURED_SAMPLES,
};
use crate::harness::{install_pi, uninstall_pi};
use crate::model_get::{
    build_install_plan, check_missing_engine_guidance, download_plan_weights,
    ensure_engine_installed, format_bytes, format_install_plan, hub_http_client,
    init_minimal_cluster_for_plan, load_and_verify, place_and_apply, resolve_model,
    search_models, ApplyOptions, DownloadProgress, DownloadStatus, EngineEnsureOutcome,
    HubConfig, PlanOptions, TargetEngine,
};
use crate::nodes::{issue_join_token, remove_node};
use crate::probe::{probe, probe_bandwidth_profile, starter_site};
use crate::render::render_all;
use crate::router::telemetry::{load_persisted_stats, PersistedStats};
use crate::router::{routing_config, run_router, RouterService};
use crate::schema::{load_and_validate, load_site, validate_site};
use crate::skills::{default_dests, install_skills, skill_names, write_prompt, INSTALL_PROMPT};
use crate::tui::{print_plain, run_top_with_options};

#[derive(Parser)]
#[command(
    name = "cuttle",
    version,
    about = "cuttle — site-as-code for heterogeneous home LLM clusters"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Detect hardware/backends and print a starter cluster.yaml
    Probe {
        #[arg(long)]
        docker: bool,
    },
    /// Validate, render, and start the native stack
    Up {
        #[arg(long)]
        init: bool,
        /// Write a cloud-only starter cluster (no local engines)
        #[arg(long)]
        cloud: bool,
        /// Do not install the cuttled user service
        #[arg(long)]
        no_daemon: bool,
        #[arg(long = "no-doctor", action = clap::ArgAction::SetFalse, default_value_t = true)]
        doctor: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Stop the native stack (engines keep running)
    Down {
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Show daemon children and backend health
    Status {
        #[arg(long)]
        cluster: Option<PathBuf>,
        /// Machine-readable output for agents and scripts
        #[arg(long)]
        json: bool,
    },
    /// Load, unload, and list models
    Model {
        #[command(subcommand)]
        cmd: ModelCmd,
    },
    /// Evict idle models from backends that report idle telemetry
    Sweep {
        #[arg(long)]
        idle_minutes: Option<f64>,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Reload controller and router config after a change
    Reload {
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// The cuttle agent skills
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },
    /// Print the canonical agent install prompt
    InstallPrompt {
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Engine helpers
    Engine {
        #[command(subcommand)]
        cmd: EngineCmd,
    },
    /// Manage cluster nodes
    Node {
        #[command(subcommand)]
        cmd: NodeCmd,
    },
    /// Add or update a machine and its engine URL
    Host {
        #[command(subcommand)]
        cmd: HostCmd,
    },
    /// Add or remove a model from a routing tier
    Tier {
        #[command(subcommand)]
        cmd: TierCmd,
    },
    /// Show or change local-only mode (no cloud endpoints at all)
    Local {
        #[command(subcommand)]
        cmd: Option<LocalCmd>,
    },
    /// Re-render and restart the stack so cluster.yaml changes take effect
    Apply {
        #[arg(long)]
        cluster: Option<PathBuf>,
        /// Do not install the cuttled user service
        #[arg(long)]
        no_daemon: bool,
    },
    /// Node agent: enroll and serve
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },
    /// Manage the cuttled service
    Daemon {
        #[arg(long, global = true)]
        cluster: Option<PathBuf>,
        #[command(subcommand)]
        cmd: DaemonCmd,
    },
    /// Validate cluster.yaml
    Validate { site: Option<PathBuf> },
    /// Render configs (litellm/controller/harness) from cluster.yaml
    Render {
        site: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Check gateway and backend health
    Doctor { site: Option<PathBuf> },
    /// Run the lifecycle controller (normally started by cuttled)
    Controller {
        #[arg(long)]
        site: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8099)]
        port: u16,
        #[arg(long)]
        sweep_seconds: Option<f64>,
    },
    /// Show where a prompt would be routed (no completion)
    Route {
        site: Option<PathBuf>,
        #[arg(long)]
        prompt: String,
        #[arg(long, default_value = "http://127.0.0.1:4000")]
        litellm: String,
        #[arg(long)]
        json: bool,
    },
    /// Run the auto-routing proxy (normally started by cuttled)
    Router {
        site: PathBuf,
        #[arg(long, default_value = "http://127.0.0.1:4001")]
        litellm: String,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 4000)]
        port: u16,
    },
    /// The cluster console (TUI)
    Top {
        #[arg(long)]
        plain: bool,
        /// Start in the fullscreen live metrics cockpit (toggle with m)
        #[arg(short = 'm', long)]
        metrics: bool,
    },
    /// Open the cuttle gateway UI in the default browser
    Gateway {
        /// Print gateway URLs without opening a browser
        #[arg(long)]
        print: bool,
        /// Open OpenAPI /docs instead of the admin /ui/
        #[arg(long)]
        docs: bool,
        /// Path to cluster.yaml
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Open the cuttle web dashboard (auto-starts in background if needed)
    Dashboard {
        #[arg(long)]
        site: Option<PathBuf>,
        #[arg(long)]
        controller_url: Option<String>,
        #[arg(long)]
        litellm_url: Option<String>,
        #[arg(long)]
        router_url: Option<String>,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8080)]
        port: u16,
        /// Run dashboard server in the foreground
        #[arg(long)]
        foreground: bool,
        /// Do not open a browser window
        #[arg(long)]
        no_open: bool,
        /// Stop the background dashboard server
        #[arg(long)]
        stop: bool,
    },
    /// Install harness integrations
    Harness {
        #[command(subcommand)]
        cmd: HarnessCmd,
    },
    /// Upgrade the cuttle binary from a GitHub release
    Upgrade {
        /// Install a specific version (e.g. 0.5.0)
        #[arg(long)]
        version: Option<String>,
        /// Report whether a newer release exists; download nothing
        #[arg(long)]
        check: bool,
        /// Restore the previous binary saved by the last upgrade
        #[arg(long)]
        rollback: bool,
    },
}

#[derive(Subcommand)]
pub enum SkillsCmd {
    /// Show the shipped skills
    List,
    /// Install the skills into a harness skills directory
    Install {
        #[arg(long)]
        dest: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ModelCmd {
    /// Load a model on demand (preflight; may evict idle models)
    Load {
        name: String,
        #[arg(long)]
        wait_ms: Option<u64>,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Unload a model (refuses with 409 while requests are live)
    Unload {
        name: String,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// List configured models, placements, context, and memory
    List {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Add a model (or a placement for an existing model)
    Add {
        name: String,
        /// Target host (auto-recommended via llmfit across cluster hosts if omitted)
        #[arg(long)]
        host: Option<String>,
        /// Backend name (alias for --engine)
        #[arg(long)]
        backend: Option<String>,
        /// Explicit engine override (omlx, llama_swap, ollama, vllm, lmstudio, mtplx, supervised)
        #[arg(long)]
        engine: Option<String>,
        #[arg(long)]
        model_id: Option<String>,
        #[arg(long)]
        memory_gb: Option<f64>,
        #[arg(long)]
        context: Option<u64>,
        #[arg(long)]
        model_file: Option<String>,
        /// Explicit quantization override (e.g. Q4_K_M, Q8_0, mlx-4bit)
        #[arg(long)]
        quant: Option<String>,
        /// Optional routing tier to assign (e.g. trivial/fast, normal/mid, heavy)
        #[arg(long)]
        tier: Option<String>,
        #[arg(long)]
        embedding: bool,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Remove a model and every reference to it
    Remove {
        name: String,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Resolve, download, place, load, and verify a model
    Get {
        /// Hugging Face repo (`owner/repo`, optional `:quant`), search query, or Ollama tag
        id: String,
        /// Target host in cluster.yaml (defaults to best local/fitting host)
        #[arg(long)]
        host: Option<String>,
        /// Target engine override (llama_cpp, llama_swap, ollama, omlx, lmstudio, vllm, mtplx)
        #[arg(long)]
        engine: Option<String>,
        /// Preferred quantization (e.g. Q4_K_M, Q8_0, 4bit)
        #[arg(long)]
        quant: Option<String>,
        /// Logical model name in cluster.yaml (defaults to derived slug)
        #[arg(long)]
        name: Option<String>,
        /// Context window override
        #[arg(long)]
        context: Option<u64>,
        /// Optional routing tier to assign (e.g. trivial, normal, heavy)
        #[arg(long)]
        tier: Option<String>,
        /// Skip interactive confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
        /// Print the resolved install plan and exit without downloading or editing cluster.yaml
        #[arg(long)]
        dry_run: bool,
        /// Skip load and completion verification after placing
        #[arg(long)]
        no_verify: bool,
        /// Use cached model catalogs only without contacting Hugging Face
        #[arg(long)]
        offline: bool,
        /// Path to cluster.yaml
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Search Hugging Face Hub (or offline cache) for models
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        offline: bool,
    },
}

#[derive(Subcommand)]
pub enum HostCmd {
    /// Add or update a host and its engine URL
    Add {
        name: String,
        /// Engine URL as you would paste it (the /v1 is added if missing)
        #[arg(long)]
        url: String,
        /// Backend name: omlx, llama_swap, ollama, vllm, lmstudio, supervised
        #[arg(long, default_value = "omlx")]
        backend: String,
        #[arg(long)]
        memory_gb: f64,
        #[arg(long)]
        ceiling_gb: Option<f64>,
        #[arg(long)]
        os: Option<String>,
        #[arg(long)]
        api_key: Option<String>,
        /// Process launcher for llama_swap-style backends
        #[arg(long)]
        launcher: Option<String>,
        /// Backend kind: managed, self-managed, or supervised (cuttle owns the process)
        #[arg(long)]
        kind: Option<String>,
        /// Supervised backend command, with {model_file}, {model_id} and {port}
        #[arg(long)]
        command: Option<String>,
        /// Supervised backend port
        #[arg(long)]
        port: Option<u64>,
        /// Supervised backend readiness path
        #[arg(long)]
        readiness_path: Option<String>,
        /// CPU/chip name (e.g. "Apple M5 Ultra")
        #[arg(long)]
        chip: Option<String>,
        /// GPU name/arch (e.g. "gfx1151", "NVIDIA GeForce RTX 4090")
        #[arg(long)]
        gpu: Option<String>,
        /// Verified host memory bandwidth in GB/s (e.g. 992)
        #[arg(long)]
        memory_bandwidth_gbps: Option<f64>,
        /// llmfit hardware profile name or JSON path (e.g. apple-m5-ultra-256gb)
        #[arg(long)]
        hardware_profile: Option<String>,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum LocalCmd {
    /// Exclude every cloud model, fallback, and endpoint (applies immediately)
    On {
        #[arg(long)]
        cluster: Option<PathBuf>,
        /// Write the change but do not restart the stack
        #[arg(long)]
        no_apply: bool,
    },
    /// Restore cloud models and fallbacks (applies immediately)
    Off {
        #[arg(long)]
        cluster: Option<PathBuf>,
        #[arg(long)]
        no_apply: bool,
    },
}

#[derive(Subcommand)]
pub enum TierCmd {
    /// Put a model in a tier
    Add {
        tier: String,
        model: String,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Take a model out of a tier
    Remove {
        tier: String,
        model: String,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum EngineCmd {
    /// Fetch the official llama.cpp llama-server binary for supervised backends
    Install,
}

#[derive(Subcommand)]
pub enum NodeCmd {
    /// Issue a join token and print the enroll command
    Add,
    /// List nodes (hosts) in the cluster
    Ls,
    /// Remove a node from cluster.yaml
    Remove { name: String },
}

#[derive(Subcommand)]
pub enum AgentCmd {
    /// Enroll this machine with a coordinator
    Join {
        coordinator: String,
        #[arg(long)]
        token: String,
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 8100)]
        port: u16,
    },
    /// Run the agent service
    Run {
        #[arg(long)]
        token: String,
        #[arg(long, default_value = "0.0.0.0")]
        host: String,
        #[arg(long, default_value_t = 8100)]
        port: u16,
    },
}

#[derive(Subcommand)]
pub enum DaemonCmd {
    /// Supervise children in the foreground
    Run,
    /// Stop the supervised children
    Stop,
    /// Install as a user service (launchd/systemd)
    Install,
    /// Remove the user service
    Uninstall,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HarnessTarget {
    Pi,
    Opencode,
    All,
}

#[derive(Subcommand)]
pub enum HarnessCmd {
    /// Configure detected harnesses (or one named target)
    Install {
        /// pi, opencode, or all (default: all detected)
        #[arg(value_enum, ignore_case = true)]
        target: Option<HarnessTarget>,
        #[arg(long)]
        site: Option<PathBuf>,
        #[arg(long)]
        pi_agent_dir: Option<PathBuf>,
        #[arg(long)]
        no_set_default: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove one harness integration (or all)
    Uninstall {
        #[arg(value_enum, ignore_case = true)]
        target: Option<HarnessTarget>,
        #[arg(long)]
        pi_agent_dir: Option<PathBuf>,
    },
    /// Show which harnesses are detected and configured
    Status {
        #[arg(long)]
        site: Option<PathBuf>,
    },
}

fn advertise_base() -> String {
    if let Ok(out) = Command::new("tailscale").args(["ip", "-4"]).output() {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(ip) = txt.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
                return format!("http://{ip}");
            }
        }
    }
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("10.255.255.255:1").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                return format!("http://{}", addr.ip());
            }
        }
    }
    "http://127.0.0.1".to_string()
}

pub fn run() -> ExitCode {
    let cli = Cli::parse();
    let Some(cmd) = cli.command else {
        let mut c = Cli::command();
        let _ = c.print_help();
        println!(
            "\nquick start:   cuttle up --init   (fresh cluster here)  ·  cuttle status   (see the running stack)"
        );
        return ExitCode::SUCCESS;
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: failed to start runtime: {e}");
            return ExitCode::from(1);
        }
    };

    let code = rt.block_on(dispatch(cmd));
    ExitCode::from(code as u8)
}

async fn dispatch(cmd: Commands) -> i32 {
    match cmd {
        Commands::Probe { docker } => {
            let info = probe().await;
            let bw = probe_bandwidth_profile(&info);
            let site_val = starter_site(&info, docker);
            match serde_yaml_ng::to_string(&site_val) {
                Ok(y) => print!("{y}"),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            }
            if let Ok(j) = serde_json::to_string(&info) {
                eprintln!("# detected: {j}");
            }
            eprintln!("# bandwidth: {}", bw.summary());
            0
        }
        Commands::Up {
            init,
            cloud,
            no_daemon,
            doctor,
            dry_run,
            cluster,
        } => cmd_up(init, cloud, no_daemon, doctor, dry_run, cluster).await,
        Commands::Down { cluster } => {
            let Some(cpath) = cluster.or_else(resolve_cluster_path) else {
                eprintln!(
                    "error: no cluster.yaml here and none recorded — nothing to stop.\n\
                     run from your cluster directory, or start one with: cuttle up --init"
                );
                return 1;
            };
            let d = Daemon::new(&cpath, None, "rendered");
            // Stop the children before the supervisor: on Linux, stopping the
            // unit takes its cgroup with it.
            let res = d.stop_children();
            let had_service = service_loaded();
            if let Err(e) = stop_service() {
                eprintln!("warning: {e}");
            }
            let stopped = if res.stopped.is_empty() {
                "-".to_string()
            } else {
                res.stopped.join(", ")
            };
            println!("stopped: {stopped}");
            if !res.not_running.is_empty() {
                println!("not running: {}", res.not_running.join(", "));
            }
            if had_service {
                println!("service stopped — `cuttle up` starts it again; it no longer respawns the stack");
            }
            println!("inference engines (your model servers) are left running by design");
            0
        }
        Commands::Status { cluster, json } => cmd_status(cluster, json).await,
        Commands::Model { cmd } => match cmd {
            ModelCmd::Load {
                name,
                wait_ms,
                cluster,
            } => cmd_model_op(Op::Ensure, &name, wait_ms, cluster).await,
            ModelCmd::Unload { name, cluster } => {
                cmd_model_op(Op::Unload, &name, None, cluster).await
            }
            ModelCmd::List { json, cluster } => cmd_model_list(json, cluster).await,
            ModelCmd::Add {
                name,
                host,
                backend,
                engine,
                model_id,
                memory_gb,
                context,
                model_file,
                quant,
                tier,
                embedding,
                cluster,
            } => cmd_model_add(
                &name,
                host.as_deref(),
                backend.as_deref(),
                engine.as_deref(),
                model_id.as_deref().unwrap_or(&name),
                memory_gb,
                context,
                model_file.as_deref(),
                quant.as_deref(),
                tier.as_deref(),
                embedding,
                cluster,
            ),
            ModelCmd::Remove { name, cluster } => cmd_model_remove(&name, cluster),
            ModelCmd::Get {
                id,
                host,
                engine,
                quant,
                name,
                context,
                tier,
                yes,
                dry_run,
                no_verify,
                offline,
                cluster,
            } => {
                cmd_model_get(
                    &id,
                    host.as_deref(),
                    engine.as_deref(),
                    quant.as_deref(),
                    name.as_deref(),
                    context,
                    tier.as_deref(),
                    yes,
                    dry_run,
                    no_verify,
                    offline,
                    cluster,
                )
                .await
            }
            ModelCmd::Search {
                query,
                limit,
                json,
                offline,
            } => cmd_model_search(&query, limit, json, offline).await,
        },
        Commands::Host { cmd } => match cmd {
            HostCmd::Add {
                name,
                url,
                backend,
                memory_gb,
                ceiling_gb,
                os,
                api_key,
                launcher,
                kind,
                command,
                port,
                readiness_path,
                chip,
                gpu,
                memory_bandwidth_gbps,
                hardware_profile,
                cluster,
            } => cmd_host_add(
                &name,
                &url,
                &backend,
                memory_gb,
                ceiling_gb,
                os.as_deref(),
                api_key.as_deref(),
                launcher.as_deref(),
                kind.as_deref(),
                command.as_deref(),
                port,
                readiness_path.as_deref(),
                chip.as_deref(),
                gpu.as_deref(),
                memory_bandwidth_gbps,
                hardware_profile.as_deref(),
                cluster,
            ),
        },
        Commands::Tier { cmd } => match cmd {
            TierCmd::Add { tier, model, cluster } => cmd_tier(&tier, &model, true, cluster),
            TierCmd::Remove { tier, model, cluster } => cmd_tier(&tier, &model, false, cluster),
        },
        Commands::Local { cmd } => match cmd {
            Some(LocalCmd::On { cluster, no_apply }) => {
                cmd_local(cluster, true, no_apply).await
            }
            Some(LocalCmd::Off { cluster, no_apply }) => {
                cmd_local(cluster, false, no_apply).await
            }
            None => cmd_local_status(None),
        },
        Commands::Apply { cluster, no_daemon } => cmd_apply(cluster, no_daemon).await,
        Commands::Sweep {
            idle_minutes,
            cluster,
        } => cmd_sweep(idle_minutes, cluster).await,
        Commands::Reload { cluster } => cmd_reload(cluster).await,
        Commands::Skills { cmd } => match cmd {
            SkillsCmd::List => {
                for name in skill_names() {
                    println!("  {name:<22} skills/{name}/SKILL.md");
                }
                0
            }
            SkillsCmd::Install { dest } => {
                let dests = match dest {
                    Some(d) => vec![d],
                    None => default_dests(),
                };
                if dests.is_empty() {
                    eprintln!(
                        "no known skills directory found — pass one explicitly:\n  cuttle skills install --dest ~/.claude/skills"
                    );
                    return 1;
                }
                for d in dests {
                    match install_skills(&d) {
                        Ok(installed) => println!("installed {} -> {d}", installed.join(", ")),
                        Err(e) => {
                            eprintln!("error: {e}");
                            return 1;
                        }
                    }
                }
                println!("your agent now knows how to run cuttle for you.");
                println!("the canonical agent prompt:  cuttle install-prompt");
                0
            }
        },
        Commands::InstallPrompt { out } => {
            if let Some(p) = out {
                match write_prompt(&p) {
                    Ok(written) => println!("wrote {}", written.display()),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                }
                return 0;
            }
            let dests = default_dests();
            if dests.is_empty() {
                println!("# no agent skills directory detected (looked for ~/.claude, ~/.config/opencode, ~/.agents)");
                println!("# install into one directory with: cuttle skills install --dest <dir>");
            } else {
                for dest in &dests {
                    match install_skills(dest) {
                        Ok(names) => println!(
                            "installed {} into {}",
                            names.join(", "),
                            dest
                        ),
                        Err(e) => eprintln!("warning: {dest}: {e}"),
                    }
                }
            }
            println!();
            println!("{INSTALL_PROMPT}");
            0
        }
        Commands::Engine { cmd } => match cmd {
            EngineCmd::Install => match install_llama_cpp(None).await {
                Ok(path) => {
                    println!("installed {}", path.display());
                    println!();
                    println!("supervised backend entry for cluster.yaml:");
                    println!("  command: '{}'", supervised_command(&path));
                    println!(
                        "point a model's placement at this backend and cuttle will boot it on demand."
                    );
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            },
        },
        Commands::Node { cmd } => cmd_node(cmd),
        Commands::Agent { cmd } => match cmd {
            AgentCmd::Join {
                coordinator,
                token,
                name,
                port,
            } => match agent_join(&coordinator, &token, &name, port).await {
                Ok((200, payload)) if payload.get("slice").is_some_and(|s| !s.is_null()) => {
                    if let Err(e) = save_slice(&payload["slice"]) {
                        eprintln!("error saving slice: {e}");
                        return 1;
                    }
                    let node_name = payload
                        .get("node")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&name);
                    println!("enrolled as {node_name} — slice saved to ~/.cuttle/agent/slice.json");
                    println!("next: run the agent service:  cuttle agent run --token {token}");
                    0
                }
                Ok((code, payload)) => {
                    let detail = payload
                        .get("error")
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| payload.to_string());
                    eprintln!("join failed ({code}): {detail}");
                    1
                }
                Err(e) => {
                    eprintln!("join failed: {e}");
                    1
                }
            },
            AgentCmd::Run { token, host, port } => match run_agent(&token, &host, port).await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            },
        },
        Commands::Daemon { cluster, cmd } => {
            let resolved = cluster.or_else(resolve_cluster_path);
            if resolved.is_none() && !matches!(cmd, DaemonCmd::Uninstall) {
                eprintln!(
                    "error: no cluster.yaml here and none recorded.\n\
                     run from your cluster directory, or start one with: cuttle up --init"
                );
                return 1;
            }
            match cmd {
                DaemonCmd::Run => {
                    let c = resolved.unwrap();
                    let d = Daemon::new(&c, None, "rendered");
                    let res = d.start_children(25.0);
                    if let Some(err) = res.error {
                        eprintln!("error: {err}");
                        return 1;
                    }
                    println!("cuttled running — supervising children until stopped");
                    d.run_forever(Duration::from_secs(10)).await;
                    0
                }
                DaemonCmd::Stop => {
                    let c = resolved.unwrap();
                    let res = Daemon::new(&c, None, "rendered").stop_children();
                    println!(
                        "stopped: {}",
                        if res.stopped.is_empty() {
                            "-".into()
                        } else {
                            res.stopped.join(", ")
                        }
                    );
                    if !res.not_running.is_empty() {
                        println!("not running: {}", res.not_running.join(", "));
                    }
                    0
                }
                DaemonCmd::Install => match install_service(resolved.unwrap()) {
                    Ok(rc) => rc,
                    Err(e) => {
                        eprintln!("error: {e}");
                        1
                    }
                },
                DaemonCmd::Uninstall => match uninstall_service() {
                    Ok(rc) => rc,
                    Err(e) => {
                        eprintln!("error: {e}");
                        1
                    }
                },
            }
        }
        Commands::Validate { site } => {
            let site = match site_or_default(site) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            match load_site(&site) {
                Ok(s) => {
                    let errors = validate_site(&s);
                    if !errors.is_empty() {
                        for err in errors {
                            eprintln!("error: {err}");
                        }
                        return 1;
                    }
                    let h_cnt = s.hosts_map().map(|m| m.len()).unwrap_or(0);
                    let m_cnt = s.models_map().map(|m| m.len()).unwrap_or(0);
                    println!("OK {} ({h_cnt} hosts, {m_cnt} models)", site.display());
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Commands::Render { site, out } => {
            let site = match site_or_default(site) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let out = out.unwrap_or_else(|| {
                site.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("rendered")
            });
            let s = match load_and_validate(&site) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            match render_all(&s, &out) {
                Ok(written) => {
                    for p in written {
                        println!("{}", p.display());
                    }
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Commands::Doctor { site } => {
            let site = match site_or_default(site) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let s = match load_and_validate(&site) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let (rows, ok) = run_doctor(&s).await;
            print_report(&rows);
            if ok { 0 } else { 1 }
        }
        Commands::Controller {
            site,
            config,
            host,
            port,
            sweep_seconds,
        } => {
            let cfg = match build_config(site.as_deref(), config.as_deref()) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let ctl = Arc::new(Controller::new(cfg));
            if let Err(e) = run_server(ctl, &host, port, sweep_seconds, site).await {
                eprintln!("error: {e}");
                return 1;
            }
            0
        }
        Commands::Route {
            site,
            prompt,
            litellm,
            json,
        } => {
            let site = match site_or_default(site) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let s = match load_and_validate(&site) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let mut cfg = routing_config(&s);
            if let Some(obj) = cfg.as_object_mut() {
                for key in ["decisioning_url", "classifier_url", "controller_url"] {
                    if let Some(val) = obj.get(key).and_then(|v| v.as_str()).map(ToString::to_string) {
                        obj.insert(
                            key.into(),
                            Value::String(val.replace("host.docker.internal", "127.0.0.1")),
                        );
                    }
                }
            }
            let r = RouterService::new(cfg, litellm, 4000);
            let mut result = r.route(&prompt).await;
            let stats = load_persisted_stats();
            let priors = day1_tps_priors(&s, stats.as_ref(), DEFAULT_MIN_MEASURED_SAMPLES);
            let routed_model = result
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("None")
                .to_string();
            let model_priors: Vec<&ModelTpsPrior> = priors
                .iter()
                .filter(|p| p.model == routed_model)
                .collect();
            if json {
                if !model_priors.is_empty() {
                    if let Some(obj) = result.as_object_mut() {
                        obj.insert(
                            "tps_priors".into(),
                            serde_json::to_value(&model_priors).unwrap_or(Value::Null),
                        );
                    }
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string())
                );
            } else {
                let tier = result.get("tier").and_then(|v| v.as_str()).unwrap_or("?");
                let color = match tier {
                    "trivial" => "\x1b[32m",
                    "normal" => "\x1b[34m",
                    "heavy" => "\x1b[33m",
                    "extreme" => "\x1b[31m",
                    _ => "",
                };
                let preflight = result
                    .get("preflight")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let wait_ms = result.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                println!("mode:      {color}{tier}\x1b[0m");
                println!("model:     {routed_model}");
                println!("preflight: {preflight} · {wait_ms}ms");
                for p in &model_priors {
                    println!("prior:     {}/{} · {}", p.host, p.backend, p.summary);
                }
                if let Some(fbs) = result.get("fallbacks").and_then(|v| v.as_array()) {
                    if !fbs.is_empty() {
                        let list: Vec<&str> = fbs.iter().filter_map(|v| v.as_str()).collect();
                        println!("fallbacks: {}", list.join(" → "));
                    }
                }
            }
            0
        }
        Commands::Router {
            site,
            litellm,
            host,
            port,
        } => {
            let s = match load_and_validate(&site) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let cfg = routing_config(&s);
            if let Err(e) = run_router(cfg, &litellm, &host, port, Some(site)).await {
                eprintln!("error: {e}");
                return 1;
            }
            0
        }
        Commands::Top { plain, metrics } => {
            let res = if plain {
                print_plain().await
            } else {
                run_top_with_options(metrics).await
            };
            match res {
                Ok(rc) => rc,
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Commands::Gateway {
            print,
            docs,
            cluster,
        } => cmd_gateway(print, docs, cluster),
        Commands::Dashboard {
            site,
            controller_url,
            litellm_url,
            router_url,
            host,
            port,
            foreground,
            no_open,
            stop,
        } => {
            cmd_dashboard(
                site,
                controller_url,
                litellm_url,
                router_url,
                host,
                port,
                foreground,
                no_open,
                stop,
            )
            .await
        }
        Commands::Harness { cmd } => match cmd {
            HarnessCmd::Install {
                target,
                site,
                pi_agent_dir,
                no_set_default,
                dry_run,
            } => {
                let site_path = match site_or_default(site) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                };
                let s = match load_and_validate(&site_path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                };
                let target = target.unwrap_or(HarnessTarget::All);
                let want_pi = matches!(target, HarnessTarget::All | HarnessTarget::Pi);
                let want_opencode =
                    matches!(target, HarnessTarget::All | HarnessTarget::Opencode);
                let pi_present = pi_agent_dir.is_some()
                    || crate::proc::home_dir().join(".pi").join("agent").exists();
                let opencode_present = crate::harness::opencode::detected();
                let mut installed_any = false;
                let mut code = 0;

                if want_pi && pi_present {
                    match install_pi(&s, pi_agent_dir.as_deref(), !no_set_default, dry_run) {
                        Ok(res) => {
                            for a in res.actions {
                                println!("{a}");
                            }
                            for b in res.backups {
                                println!("backup {b}");
                            }
                            println!("pi        virtual model {}", res.virtual_model);
                            installed_any = true;
                        }
                        Err(e) => {
                            eprintln!("error: pi: {e}");
                            code = 1;
                        }
                    }
                } else if target == HarnessTarget::Pi {
                    eprintln!("error: Pi not detected (~/.pi/agent missing); pass --pi-agent-dir");
                    code = 1;
                }

                if want_opencode && opencode_present {
                    match crate::harness::opencode::install(&s, None, dry_run) {
                        Ok(res) => {
                            for a in res.actions {
                                println!("{a}");
                            }
                            for b in res.backups {
                                println!("backup {}", b.display());
                            }
                            println!("opencode  {}  (model: auto)", res.url);
                            installed_any = true;
                        }
                        Err(e) => {
                            eprintln!("error: opencode: {e}");
                            code = 1;
                        }
                    }
                } else if target == HarnessTarget::Opencode {
                    eprintln!("error: OpenCode config not detected (~/.config/opencode)");
                    code = 1;
                }

                if !installed_any && code == 0 {
                    println!("no harness detected — nothing to configure");
                }

                let port = s
                    .gateway_map()
                    .and_then(|g| g.get(serde_yaml_ng::Value::from("port")))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(4000);
                let key = s
                    .gateway_map()
                    .and_then(|g| g.get(serde_yaml_ng::Value::from("master_key")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(3))
                    .build()
                    .ok();
                if let Some(client) = client {
                    let url = format!("http://127.0.0.1:{port}/v1/models");
                    let mut req = client.get(url);
                    if !key.is_empty() {
                        req = req.header("Authorization", format!("Bearer {key}"));
                    }
                    match req.send().await {
                        Ok(resp) if resp.status().is_success() => {
                            println!("verified  gateway :{port} answers (model: auto)");
                        }
                        Ok(resp) => {
                            let code = resp.status().as_u16();
                            if code == 401 || code == 403 {
                                println!(
                                    "warning gateway :{port} rejected the key (HTTP {code}) —                                      check gateway.master_key in cluster.yaml"
                                );
                            } else {
                                println!("warning gateway :{port} returned HTTP {code}");
                            }
                        }
                        Err(_) => println!(
                            "note      gateway :{port} is not answering yet — run `cuttle up`"
                        ),
                    }
                }
                if installed_any && !dry_run && code == 0 {
                    println!("restart the harness to pick up the provider");
                }
                code
            }
            HarnessCmd::Uninstall {
                target,
                pi_agent_dir,
            } => {
                let target = target.unwrap_or(HarnessTarget::All);
                let mut code = 0;
                if matches!(target, HarnessTarget::All | HarnessTarget::Pi) {
                    match uninstall_pi(pi_agent_dir.as_deref()) {
                        Ok(res) => {
                            if res.actions.is_empty() {
                                println!("pi: nothing to uninstall");
                            } else {
                                for a in res.actions {
                                    println!("{a}");
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("error: pi: {e}");
                            code = 1;
                        }
                    }
                }
                if matches!(target, HarnessTarget::All | HarnessTarget::Opencode) {
                    match crate::harness::opencode::uninstall(None) {
                        Ok(true) => println!("opencode: provider removed"),
                        Ok(false) => println!("opencode: nothing to uninstall"),
                        Err(e) => {
                            eprintln!("error: opencode: {e}");
                            code = 1;
                        }
                    }
                }
                code
            }
            HarnessCmd::Status { site } => {
                let site_path = match site_or_default(site) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                };
                let s = match load_and_validate(&site_path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                };
                let pi_present = crate::proc::home_dir().join(".pi").join("agent").exists();
                let oc_present = crate::harness::opencode::detected();
                let oc_configured = std::fs::read_to_string(
                    crate::harness::opencode::config_path(),
                )
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| {
                    v.get("provider")
                        .and_then(|p| p.get("litellm"))
                        .is_some()
                        .then_some(())
                })
                .is_some();
                println!(
                    "pi        {}",
                    if pi_present { "detected" } else { "not detected" }
                );
                println!(
                    "opencode  {}",
                    if oc_configured {
                        "configured"
                    } else if oc_present {
                        "detected, not configured"
                    } else {
                        "not detected"
                    }
                );
                let port = s
                    .gateway_map()
                    .and_then(|g| g.get(serde_yaml_ng::Value::from("port")))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(4000);
                println!("gateway   http://127.0.0.1:{port}/v1  (model: auto)");
                0
            }
        },
        Commands::Upgrade {
            version,
            check,
            rollback,
        } => cmd_upgrade(version, check, rollback).await,
    }
}

async fn cmd_upgrade(version: Option<String>, check: bool, rollback: bool) -> i32 {
    use crate::upgrade::{self, Options, Report, Settings};

    if rollback && (check || version.is_some()) {
        eprintln!("error: --rollback cannot be combined with --check or --version");
        return 1;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: cannot locate the running binary: {e}");
            return 1;
        }
    };
    let opts = Options {
        version,
        check,
        rollback,
    };
    let settings = Settings::from_env();
    match upgrade::run(&opts, &exe, upgrade::VERSION, &settings).await {
        Ok(Report::UpToDate { current }) => {
            println!("cuttle {current} is up to date");
            0
        }
        Ok(Report::NewerAvailable { current, latest }) => {
            println!("cuttle {current} → {latest} available (run `cuttle upgrade`)");
            0
        }
        Ok(Report::Installed { from, to, backup }) => {
            println!("upgraded cuttle {from} → {to}");
            println!("previous binary: {}", backup.display());
            println!("a running stack keeps using the old code until `cuttle apply`");
            0
        }
        Ok(Report::RolledBack { restored, version }) => {
            println!("restored {} (cuttle {version})", restored.display());
            println!("a running stack keeps using the old code until `cuttle apply`");
            0
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    }
}

async fn cmd_up(
    init: bool,
    cloud: bool,
    no_daemon: bool,
    doctor: bool,
    dry_run: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    let cluster_path = explicit
        .or_else(|| {
            // In a repo, the repo copy is the source of truth: `up --init`
            // writes ./cluster.yaml, not the home fallback.
            (init && in_git_worktree())
                .then(|| std::env::current_dir().ok().map(|d| d.join("cluster.yaml")))
                .flatten()
        })
        .or_else(resolve_cluster_path)
        .unwrap_or_else(default_cluster_path);

    if !cluster_path.exists() {
        if !init {
            eprintln!(
                "error: no cluster.yaml found.\n  \
                 run `cuttle up --init` to create {}",
                cluster_path.display()
            );
            return 1;
        }
        if cloud {
            if let Some(parent) = cluster_path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    eprintln!("error creating {}: {e}", parent.display());
                    return 1;
                }
            }
            if let Err(e) = std::fs::write(&cluster_path, CLOUD_ONLY) {
                eprintln!("error writing {}: {e}", cluster_path.display());
                return 1;
            }
            println!(
                "wrote {} (cloud-only: set OPENAI_API_KEY to route)",
                cluster_path.display()
            );
        } else {
            let info = probe().await;
            if info.backends.is_empty() {
                print_no_engines();
                return 1;
            }
            let starter = starter_site(&info, false);
            let yaml = match serde_yaml_ng::to_string(&starter) {
                Ok(y) => y,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            if let Some(parent) = cluster_path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    eprintln!("error creating {}: {e}", parent.display());
                    return 1;
                }
            }
            if let Err(e) = std::fs::write(&cluster_path, yaml) {
                eprintln!("error writing {}: {e}", cluster_path.display());
                return 1;
            }
            let detected = info
                .backends
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "wrote {} (detected backends: {detected})",
                cluster_path.display()
            );
        }
    }

    let site = match load_and_validate(&cluster_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let (router_port, controller_port, litellm_port) = cluster_ports(Some(&cluster_path));
    let h_cnt = site.hosts_map().map(|m| m.len()).unwrap_or(0);
    let m_cnt = site.models_map().map(|m| m.len()).unwrap_or(0);

    if dry_run {
        println!(
            "cluster:   {} ({h_cnt} hosts, {m_cnt} models)",
            cluster_path.display()
        );
        println!("router:    127.0.0.1:{router_port}   controller: 127.0.0.1:{controller_port}");
        println!("litellm:   127.0.0.1:{litellm_port}");
        println!("children:  cuttle-controller, cuttle-litellm, cuttle-router");
        println!("validate + render would run; nothing is written on --dry-run");
        return 0;
    }

    let out = cluster_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("rendered");
    if let Err(e) = render_all(&site, &out) {
        eprintln!("error rendering: {e}");
        return 1;
    }
    let key = match ensure_master_key(&cluster_path) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("error ensuring master_key: {e}");
            return 1;
        }
    };

    let children = default_children(&cluster_path, &out, router_port, controller_port, litellm_port);
    let names: Vec<String> = children.iter().map(|c| c.name.clone()).collect();
    let daemon = Daemon::new(&cluster_path, Some(children), &out);
    println!("+ cuttled native stack: {}", names.join(", "));

    let res = daemon.start_children(25.0);
    if let Some(err) = res.error {
        eprintln!("error: {err}");
        if !res.started.is_empty() {
            eprintln!(
                "note: partially started: {} — re-run after fixing",
                res.started.join(", ")
            );
        }
        return 1;
    }
    println!(
        "  started:  {}",
        if res.started.is_empty() {
            "-".into()
        } else {
            res.started.join(", ")
        }
    );
    println!(
        "  adopted:  {}",
        if res.adopted.is_empty() {
            "-".into()
        } else {
            res.adopted.join(", ")
        }
    );
    let _ = record_cluster_path(&cluster_path);

    if !no_daemon {
        if service_loaded() && service_is_current(&cluster_path) {
            println!("  service    already running");
        } else {
            if service_loaded() {
                println!("  service    refreshed — the unit definition had changed");
            }
            match install_service(&cluster_path) {
                Ok(_) => println!(
                    "  service    installed — cuttled starts at login (`cuttle daemon uninstall` to remove)"
                ),
                Err(e) => eprintln!("warning: could not install the cuttled service: {e}"),
            }
        }
    }

    println!();
    println!("stack is up:");
    println!("  router     http://127.0.0.1:{router_port}   (use model: \"auto\")");
    println!(
        "  dashboard  cuttle dashboard --site {}",
        cluster_path.display()
    );
    println!("  key        {key}");
    println!("  stop       cuttle down");

    if doctor {
        let (rows, ok) = run_doctor(&site).await;
        println!();
        print_report(&rows);
        if !ok {
            println!("\nwarning: stack is running, but some backends are unreachable; see above");
        }
    }
    0
}

async fn cmd_status(explicit: Option<PathBuf>, json_out: bool) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!(
            "error: no cluster.yaml here and none recorded.\n\
             run from your cluster directory, or start one with: cuttle up --init"
        );
        return 1;
    };
    let daemon = Daemon::new(&cluster, None, "rendered");
    let state = daemon.status();

    let (_, controller_port, _) = cluster_ports(Some(&cluster));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("status client");
    let ctl = match client
        .get(format!("http://127.0.0.1:{controller_port}/state"))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => resp.json::<Value>().await.ok(),
        _ => None,
    };

    let stats = load_persisted_stats();
    let tps_priors = load_site(&cluster)
        .ok()
        .map(|s| day1_tps_priors(&s, stats.as_ref(), DEFAULT_MIN_MEASURED_SAMPLES))
        .unwrap_or_default();

    if json_out {
        let mut children = serde_json::Map::new();
        for (name, info) in &state.children {
            children.insert(
                name.clone(),
                serde_json::json!({
                    "alive": info.alive,
                    "healthy": info.healthy,
                    "pid": info.pid,
                    "port": info.port,
                }),
            );
        }
        let out = serde_json::json!({
            "cluster": state.cluster,
            "children": Value::Object(children),
            "controller": ctl,
            "tps_priors": tps_priors,
        });
        if let Ok(text) = serde_json::to_string_pretty(&out) {
            println!("{text}");
        }
        return 0;
    }

    println!("cluster: {}", state.cluster);
    let mut keys: Vec<&String> = state.children.keys().collect();
    keys.sort();
    for name in keys {
        let info = &state.children[name];
        let mark = if info.alive && info.healthy {
            "up"
        } else if info.alive {
            "starting"
        } else {
            "down"
        };
        let pid = info
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "  {:<18} {:<9} pid {}  port {}",
            name, mark, pid, info.port
        );
    }

    match ctl {
        Some(ctl) => {
            let backends = ctl.get("backends").and_then(|v| v.as_object());
            let bcount = backends.map(|m| m.len()).unwrap_or(0);
            let loaded: usize = backends
                .map(|m| {
                    m.values()
                        .filter_map(|b| b.get("models").and_then(|x| x.as_array()).map(|a| a.len()))
                        .sum()
                })
                .unwrap_or(0);
            println!("  backends reporting: {bcount}, models loaded: {loaded}");
            if let Some(bmap) = backends {
                for (k, b) in bmap {
                    let err = b
                        .get("error")
                        .filter(|v| !v.is_null())
                        .and_then(|v| v.as_str());
                    if let Some(e) = err {
                        let sup = b
                            .get("capabilities")
                            .and_then(|c| c.get("supervise"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if e.contains("refused") || e.contains("unreachable") {
                            let note = if sup {
                                "supervised, starts on demand"
                            } else {
                                "not running"
                            };
                            println!("    {k}: {note}");
                        } else {
                            println!("    {k}: unreachable ({e})");
                        }
                    } else {
                        let n = b
                            .get("models")
                            .and_then(|v| v.as_array())
                            .map(|a| a.len())
                            .unwrap_or(0);
                        println!("    {k}: {n} loaded");
                    }
                }
            }
        }
        None => {
            println!("  controller state unavailable (is the stack up? run `cuttle up`)");
        }
    }
    if !tps_priors.is_empty() {
        println!("  throughput priors:");
        for p in &tps_priors {
            println!("    {:<20} {}/{:<12} {}", p.model, p.host, p.backend, p.summary);
        }
    }
    0
}

#[derive(Clone, Copy)]
enum Op {
    Ensure,
    Unload,
}

async fn cmd_model_op(
    op: Op,
    name: &str,
    wait_ms: Option<u64>,
    explicit: Option<PathBuf>,
) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let (_, controller_port, _) = cluster_ports(Some(&cluster));
    let path = match op {
        Op::Ensure => {
            let mut q = format!(
                "/ensure?model={}",
                urlencoding::encode(name)
            );
            if let Some(w) = wait_ms {
                q.push_str(&format!("&wait_ms={w}"));
            }
            q
        }
        Op::Unload => format!("/unload?model={}", urlencoding::encode(name)),
    };
    let url = format!("http://127.0.0.1:{controller_port}{path}");
    let client = match reqwest::Client::builder().no_proxy().build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match client.post(&url).timeout(Duration::from_secs(180)).send().await {
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                if let Ok(pretty) = serde_json::to_string_pretty(&v) {
                    println!("{pretty}");
                }
            } else if !body.is_empty() {
                println!("{body}");
            }
            if status.is_success() {
                0
            } else {
                eprintln!("controller returned HTTP {}", status.as_u16());
                1
            }
        }
        Err(e) => {
            eprintln!("error: controller unreachable ({e}) — is the stack up? run `cuttle up`");
            1
        }
    }
}

async fn cmd_sweep(idle_minutes: Option<f64>, explicit: Option<PathBuf>) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let (_, controller_port, _) = cluster_ports(Some(&cluster));
    let mut path = String::from("/sweep");
    if let Some(m) = idle_minutes {
        path.push_str(&format!("?idle_minutes={m}"));
    }
    let url = format!("http://127.0.0.1:{controller_port}{path}");
    let client = match reqwest::Client::builder().no_proxy().build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match client.post(&url).timeout(Duration::from_secs(180)).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(v) => {
                if let Ok(pretty) = serde_json::to_string_pretty(&v) {
                    println!("{pretty}");
                }
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        },
        Ok(resp) => {
            eprintln!("controller returned HTTP {}", resp.status().as_u16());
            1
        }
        Err(e) => {
            eprintln!("error: controller unreachable ({e}) — is the stack up?");
            1
        }
    }
}

async fn cmd_reload(explicit: Option<PathBuf>) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let (router_port, controller_port, _) = cluster_ports(Some(&cluster));
    let client = match reqwest::Client::builder().no_proxy().build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut ok = true;
    for (label, url) in [
        (
            "controller",
            format!("http://127.0.0.1:{controller_port}/reload"),
        ),
        ("router", format!("http://127.0.0.1:{router_port}/reload")),
    ] {
        match client.post(&url).timeout(Duration::from_secs(60)).send().await {
            Ok(resp) if resp.status().is_success() => println!("{label}: reloaded"),
            Ok(resp) => {
                eprintln!("{label}: HTTP {}", resp.status().as_u16());
                ok = false;
            }
            Err(e) => {
                eprintln!("{label}: unreachable ({e})");
                ok = false;
            }
        }
    }
    if ok {
        0
    } else {
        1
    }
}

async fn cmd_local(explicit: Option<PathBuf>, enabled: bool, no_apply: bool) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match set_local_only(&path, enabled) {
        Ok(change) => {
            print_change(change, Apply::Restart);
            if no_apply {
                return 0;
            }
            cmd_apply(Some(path), false).await
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn cmd_local_status(explicit: Option<PathBuf>) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let site = match load_and_validate(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let enabled = site
        .gateway_map()
        .and_then(|g| g.get(serde_yaml_ng::Value::from("local_only")))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    println!("local-only: {}", if enabled { "on" } else { "off" });
    if enabled {
        let cloud: Vec<String> = site
            .models_map()
            .map(|models| {
                models
                    .iter()
                    .filter(|(_, v)| {
                        v.as_mapping()
                            .and_then(|m| m.get(serde_yaml_ng::Value::from("cloud")))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                    })
                    .filter_map(|(k, _)| k.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        println!(
            "cloud models excluded at render: {}",
            if cloud.is_empty() {
                "-".to_string()
            } else {
                cloud.join(", ")
            }
        );
        let decisioning = site
            .get("decisioning")
            .and_then(|v| v.as_mapping())
            .and_then(|d| d.get(serde_yaml_ng::Value::from("base_url")))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !decisioning.is_empty() && !crate::render::host_is_local(decisioning) {
            println!("decisioning: off-box — the router falls back to the heuristic");
        } else {
            println!("decisioning: local");
        }
        println!("verify with: cuttle doctor");
    } else {
        println!("cloud models active: run `cuttle local on` to exclude them");
    }
    0
}

/// How a change reaches a running stack.
#[derive(Clone, Copy, PartialEq)]
enum Apply {
    /// Re-render and restart children (`cuttle apply`).
    Restart,
    /// Reload the router and controller only (`cuttle reload`).
    Reload,
}

fn print_change(change: Change, apply: Apply) {
    println!("{}", change.summary);
    println!("wrote {}", change.path.display());
    match change.backup {
        Some(backup) => println!("backup {}", backup.display()),
        None => println!("backup none — this file did not exist yet"),
    }
    println!(
        "take effect with: {}",
        match apply {
            Apply::Restart => "cuttle apply",
            Apply::Reload => "cuttle reload",
        }
    );
}

fn telemetry_samples_for_fit(stats: Option<&PersistedStats>) -> Vec<MeasuredSample> {
    let Some(stats) = stats else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (model, nodes) in &stats.models {
        for (node, ns) in nodes {
            if let Some(tps) = ns.avg_tps() {
                if let Some((host, engine)) = node.split_once('/') {
                    out.push(MeasuredSample {
                        host: host.to_string(),
                        engine: engine.to_string(),
                        model: model.clone(),
                        tok_s: tps,
                        samples: ns.requests as u32,
                    });
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn cmd_host_add(
    name: &str,
    url: &str,
    backend: &str,
    memory_gb: f64,
    ceiling_gb: Option<f64>,
    os: Option<&str>,
    api_key: Option<&str>,
    launcher: Option<&str>,
    kind: Option<&str>,
    command: Option<&str>,
    port: Option<u64>,
    readiness_path: Option<&str>,
    chip: Option<&str>,
    gpu: Option<&str>,
    memory_bandwidth_gbps: Option<f64>,
    hardware_profile: Option<&str>,
    explicit: Option<PathBuf>,
) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let detected_os = crate::probe::detect_os();
    let local = url.contains("127.0.0.1") || url.contains("localhost");
    let os = match os {
        Some(os) => os.to_string(),
        None if local => detected_os,
        None => {
            eprintln!(
                "error: --os is required for a remote host ({url}) — the local machine's \
                 '{detected_os}' is almost certainly not it"
            );
            return 1;
        }
    };
    match add_host(
        &path,
        name,
        &os,
        memory_gb,
        ceiling_gb,
        backend,
        url,
        api_key,
        launcher,
        kind,
        command,
        port,
        readiness_path,
    ) {
        Ok(mut change) => {
            if chip.is_some()
                || gpu.is_some()
                || memory_bandwidth_gbps.is_some()
                || hardware_profile.is_some()
            {
                match set_host_hardware(
                    &path,
                    name,
                    chip,
                    gpu,
                    memory_bandwidth_gbps,
                    hardware_profile,
                ) {
                    Ok(hw_change) => change.summary = format!("{}; {}", change.summary, hw_change.summary),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                }
            }
            print_change(change, Apply::Restart);
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_model_add(
    name: &str,
    host: Option<&str>,
    backend: Option<&str>,
    engine: Option<&str>,
    model_id: &str,
    memory_gb: Option<f64>,
    context: Option<u64>,
    model_file: Option<&str>,
    quant: Option<&str>,
    tier: Option<&str>,
    embedding: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let site = match load_and_validate(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let stats = load_persisted_stats();
    let measured_samples = telemetry_samples_for_fit(stats.as_ref());
    let engine_override = engine.or(backend).map(ToString::to_string);
    let req = EngineSelectionRequest {
        model_query: model_id.to_string(),
        explicit_model: None,
        gguf_path: model_file.map(PathBuf::from).filter(|p| p.exists()),
        model_override: None,
        available_engines: Vec::new(),
        engine_override: engine_override.clone(),
        context: context.and_then(|c| u32::try_from(c).ok()),
        quant_override: quant.map(ToString::to_string),
        measured_samples,
        min_measured_samples: Some(DEFAULT_MIN_MEASURED_SAMPLES),
    };

    let (chosen_host, chosen_backend, inferred_mem, suggested_cluster_tier) = match host {
        Some(h) => {
            let Some(host_spec) = host_spec_from_site(&site, h) else {
                eprintln!("error: unknown host '{h}' in {}", path.display());
                return 1;
            };
            if let Some(ref ov) = engine_override {
                // Explicit `--engine` or `--backend`: honor override and print source/estimate if available.
                match rank_engines(&host_spec, &req) {
                    Ok(ranking) => {
                        println!("{}", ranking.summary_line);
                        if let Some(warn) = &ranking.fallback_warning {
                            eprintln!("warning: {warn}");
                        }
                        let (stier, _) = suggest_initial_tier(
                            7.0,
                            memory_gb.unwrap_or(ranking.chosen.memory_required_gb),
                            ranking.chosen.effective_tps.unwrap_or(40.0),
                            host_spec.effective_ceiling_gb(),
                        );
                        (
                            h.to_string(),
                            ov.clone(),
                            Some(ranking.chosen.memory_required_gb),
                            Some(stier.cluster_tier_name().to_string()),
                        )
                    }
                    Err(e) => {
                        // Still allow explicit `--backend` with explicit `--memory-gb` for remote hosts.
                        if memory_gb.is_some() {
                            (h.to_string(), ov.clone(), memory_gb, None)
                        } else {
                            eprintln!("error: {e}");
                            return 1;
                        }
                    }
                }
            } else {
                match rank_engines(&host_spec, &req) {
                    Ok(ranking) => {
                        println!("{}", ranking.summary_line);
                        let (stier, sreason) = suggest_initial_tier(
                            7.0,
                            ranking.chosen.memory_required_gb,
                            ranking.chosen.effective_tps.unwrap_or(40.0),
                            host_spec.effective_ceiling_gb(),
                        );
                        if !embedding {
                            println!("suggested tier: {sreason}");
                        }
                        (
                            h.to_string(),
                            ranking.chosen.engine,
                            Some(ranking.chosen.memory_required_gb),
                            Some(stier.cluster_tier_name().to_string()),
                        )
                    }
                    Err(refusal) => {
                        eprintln!("error: {refusal}");
                        return 1;
                    }
                }
            }
        }
        None => match recommend_placement(&site, &req) {
            Ok(rec) => match rec.recommended {
                Some(pick) => {
                    println!("engine {}: ~{:.0} tok/s ({})", pick.engine, pick.effective_tps, match &pick.tps_source {
                        crate::fit::TpsSource::Measured { samples, .. } => format!("measured, n={samples}"),
                        crate::fit::TpsSource::LlmfitEstimate { .. } => "llmfit estimate".to_string(),
                        crate::fit::TpsSource::ManualOverride { reason } => reason.clone(),
                    });
                    println!("placement: {}", pick.reasoning);
                    (
                        pick.host,
                        pick.engine,
                        Some(pick.estimated_memory_gb),
                        Some(pick.cluster_tier),
                    )
                }
                None => {
                    let skipped: Vec<String> = rec
                        .skipped_hosts
                        .iter()
                        .map(|s| format!("{}: {}", s.host, s.reason))
                        .collect();
                    eprintln!("error: no host fits '{model_id}' ({})", skipped.join("; "));
                    return 1;
                }
            },
            Err(refusal) => {
                eprintln!("error: {refusal}");
                return 1;
            }
        },
    };

    let resolved_mem = memory_gb.or(inferred_mem);
    match add_model(
        &path,
        name,
        &chosen_host,
        &chosen_backend,
        model_id,
        resolved_mem,
        context,
        model_file,
        embedding,
    ) {
        Ok(change) => {
            print_change(change, Apply::Restart);
            let target_tier = tier.map(ToString::to_string).or_else(|| {
                if host.is_none() && !embedding {
                    suggested_cluster_tier
                } else {
                    None
                }
            });
            if let Some(t) = target_tier {
                if !embedding {
                    if let Err(e) = set_tier(&path, &t, name, true) {
                        eprintln!("warning: could not assign tier '{t}': {e}");
                    } else {
                        println!("assigned tier '{t}' -> {name}");
                    }
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn cmd_model_remove(name: &str, explicit: Option<PathBuf>) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match remove_model(&path, name) {
        Ok(change) => {
            print_change(change, Apply::Restart);
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn cmd_tier(tier: &str, model: &str, present: bool, explicit: Option<PathBuf>) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match set_tier(&path, tier, model, present) {
        Ok(change) => {
            print_change(change, Apply::Reload);
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

async fn cmd_apply(explicit: Option<PathBuf>, no_daemon: bool) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let daemon = Daemon::new(&cluster, None, "rendered");
    let _ = daemon.stop_children();
    println!("applying {}…", cluster.display());
    cmd_up(false, false, no_daemon, true, false, Some(cluster)).await
}

async fn cmd_model_list(json_out: bool, explicit: Option<PathBuf>) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let site = match load_and_validate(&cluster) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let stats = load_persisted_stats();
    let priors = day1_tps_priors(&site, stats.as_ref(), DEFAULT_MIN_MEASURED_SAMPLES);
    let prior_map: std::collections::HashMap<(String, String, String), &ModelTpsPrior> = priors
        .iter()
        .map(|p| ((p.model.clone(), p.host.clone(), p.backend.clone()), p))
        .collect();

    let mut out = Vec::new();
    if let Some(models) = site.models_map() {
        for (key, value) in models {
            let Some(name) = key.as_str() else { continue };
            let Some(model) = value.as_mapping() else {
                continue;
            };
            let cloud = model
                .get(serde_yaml_ng::Value::from("cloud"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let memory = model
                .get(serde_yaml_ng::Value::from("memory_gb"))
                .and_then(|v| v.as_f64());
            let mut placements = Vec::new();
            for p in site.placements(name) {
                let h = p.get(serde_yaml_ng::Value::from("host")).and_then(|v| v.as_str());
                let b = p.get(serde_yaml_ng::Value::from("backend")).and_then(|v| v.as_str());
                let mid = p.get(serde_yaml_ng::Value::from("model_id")).and_then(|v| v.as_str());
                let prior = h.zip(b).and_then(|(hn, bn)| {
                    prior_map.get(&(name.to_string(), hn.to_string(), bn.to_string())).copied()
                });
                let (estimated_tps, tps_source, tps_summary) = match prior.map(|pr| &pr.status) {
                    Some(TpsPriorStatus::Measured { tps, samples, .. }) => {
                        (Some(*tps), Some(format!("measured, n={samples}")), prior.map(|p| p.summary.clone()))
                    }
                    Some(TpsPriorStatus::Estimated { tps, .. }) => {
                        (Some(*tps), Some("llmfit".to_string()), prior.map(|p| p.summary.clone()))
                    }
                    Some(TpsPriorStatus::SkippedFallback { reason }) => {
                        (None, Some(format!("skipped_fallback: {reason}")), prior.map(|p| p.summary.clone()))
                    }
                    Some(TpsPriorStatus::Unavailable { reason }) => {
                        (None, Some(format!("unavailable: {reason}")), prior.map(|p| p.summary.clone()))
                    }
                    None => (None, None, None),
                };
                placements.push(serde_json::json!({
                    "host": h,
                    "backend": b,
                    "model_id": mid,
                    "context": p.get(serde_yaml_ng::Value::from("context")).and_then(|v| v.as_u64()),
                    "estimated_tps": estimated_tps,
                    "tps_source": tps_source,
                    "tps_summary": tps_summary,
                }));
            }
            out.push(serde_json::json!({
                "name": name,
                "cloud": cloud,
                "memory_gb": memory,
                "placements": placements,
            }));
        }
    }
    // Free memory per host: live soft-limit headroom from the controller,
    // so placement decisions can be sanity-checked from the CLI.
    let (_, controller_port, _) = cluster_ports(Some(&cluster));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .ok();
    let state: Option<Value> = match client {
        Some(c) => {
            let resp = c
                .get(format!("http://127.0.0.1:{controller_port}/state"))
                .send()
                .await
                .ok()
                .and_then(|r| r.error_for_status().ok());
            match resp {
                Some(r) => r.json::<Value>().await.ok(),
                None => None,
            }
        }
        None => None,
    };
    let hosts: Vec<(String, f64, Option<f64>)> = state
        .and_then(|state| {
            state["backends"].as_object().map(|backends| {
                let mut rows: Vec<(String, f64, Option<f64>)> = backends
                    .iter()
                    .filter_map(|(key, b)| {
                        let used = b["used_gb"].as_f64()?;
                        let free = match b["soft_gb"].as_f64() {
                            Some(soft) => soft - used,
                            None => b["max_gb"].as_f64()? - used,
                        };
                        Some((key.clone(), used, Some(free)))
                    })
                    .collect();
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                rows
            })
        })
        .unwrap_or_default();

    if json_out {
        if let Ok(text) = serde_json::to_string_pretty(&Value::Array(out)) {
            println!("{text}");
        }
        if !hosts.is_empty() {
            let hosts_json: Vec<Value> = hosts
                .iter()
                .map(|(key, used, free)| {
                    json!({
                        "host": key,
                        "used_gb": used,
                        "free_gb": free.unwrap_or(f64::NAN),
                    })
                })
                .collect();
            if let Ok(text) = serde_json::to_string_pretty(&Value::Array(hosts_json)) {
                println!("{text}");
            }
        }
        return 0;
    }
    for (key, used, free) in &hosts {
        match free {
            Some(free) => println!("{key:<24} {used:>6.1} GB used, {free:.1} GB free"),
            None => println!("{key:<24} {used:>6.1} GB used"),
        }
    }
    if !hosts.is_empty() {
        println!();
    }
    for m in out {
        let name = m["name"].as_str().unwrap_or("?");
        let mem = m["memory_gb"]
            .as_f64()
            .map(|v| format!("{v} GB"))
            .unwrap_or_else(|| "-".to_string());
        if m["cloud"].as_bool() == Some(true) {
            println!("{name:<24} cloud");
            continue;
        }
        let placements: Vec<String> = m["placements"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        let base = format!(
                            "{}/{}:{}",
                            p["host"].as_str()?,
                            p["backend"].as_str()?,
                            p["model_id"].as_str().unwrap_or("?")
                        );
                        match p["tps_summary"].as_str() {
                            Some(summary) => Some(format!("{base} [{summary}]")),
                            None => Some(base),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        println!("{name:<24} {mem:<10} {}", placements.join(", "));
    }
    0
}

async fn cmd_model_search(query: &str, limit: usize, json_out: bool, offline: bool) -> i32 {
    let cfg = HubConfig {
        offline,
        ..Default::default()
    };
    let client = match hub_http_client(&cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let results = match search_models(&client, &cfg, query, limit).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if json_out {
        if let Ok(text) = serde_json::to_string_pretty(&results) {
            println!("{text}");
        }
        return 0;
    }
    if results.is_empty() {
        println!("no models found matching '{query}'");
        return 0;
    }
    for m in results {
        let params = m.parameter_count.as_deref().unwrap_or("-");
        let quants = if m.quant_variants.is_empty() {
            m.total_bytes.map(format_bytes).unwrap_or_else(|| "-".into())
        } else {
            let names: Vec<&str> = m
                .quant_variants
                .iter()
                .take(4)
                .map(|q| q.quant.as_str())
                .collect();
            names.join(", ")
        };
        let src = if m.from_cache { " [cached]" } else { "" };
        println!(
            "{:<44} {:<7} {:<11} {:>7} dl  {}{src}",
            m.id, params, m.format, m.downloads, quants
        );
    }
    0
}

#[allow(clippy::too_many_arguments)]
async fn cmd_model_get(
    id: &str,
    host: Option<&str>,
    engine: Option<&str>,
    quant: Option<&str>,
    name: Option<&str>,
    context: Option<u64>,
    tier: Option<&str>,
    yes: bool,
    dry_run: bool,
    no_verify: bool,
    offline: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    use std::io::{IsTerminal, Write};

    let parsed_engine = match engine.map(str::parse::<TargetEngine>).transpose() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let (cluster_path, site) = match explicit {
        Some(path) => {
            if !path.exists() {
                eprintln!("error: site file not found: {}", path.display());
                return 1;
            }
            match load_and_validate(&path) {
                Ok(s) => (path, Some(s)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            }
        }
        None => match resolve_cluster_path() {
            Some(path) => match load_and_validate(&path) {
                Ok(s) => (path, Some(s)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            None => (default_cluster_path(), None),
        },
    };

    let mut cfg = HubConfig {
        offline,
        ..Default::default()
    };
    if let (Some(s), Some(h)) = (site.as_ref(), host) {
        if let Some(ctrl) = s
            .host_backend(h, "ollama")
            .and_then(|b| b.get(serde_yaml_ng::Value::from("control_url")).and_then(|v| v.as_str()))
        {
            cfg.ollama_api_base = ctrl.to_string();
        }
    }

    let client = match hub_http_client(&cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let resolved = match resolve_model(&client, &cfg, id, quant, parsed_engine).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let plan_opts = PlanOptions {
        target_host: host.map(ToString::to_string),
        engine: parsed_engine,
        model_name: name.map(ToString::to_string),
        context,
        tier: tier.map(ToString::to_string),
    };
    let mut plan = match build_install_plan(&cfg, &resolved, site.as_ref(), &plan_opts) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    if plan.engine == TargetEngine::Ollama {
        if let Some(s) = site.as_ref() {
            if let Some(ctrl) = s
                .host_backend(&plan.target_host, "ollama")
                .and_then(|b| b.get(serde_yaml_ng::Value::from("control_url")).and_then(|v| v.as_str()))
            {
                cfg.ollama_api_base = ctrl.to_string();
            }
        }
    }

    println!("{}", format_install_plan(&plan));
    if site.is_none() {
        println!(
            "  cluster:  will create starter cluster at {}",
            cluster_path.display()
        );
    }

    if dry_run {
        return 0;
    }

    // Check non-auto-installable engine guidance before prompting or downloading anything.
    if let Some(missing) = check_missing_engine_guidance(&client, &cfg, &plan, site.as_ref()).await {
        eprintln!("\nerror: {}", missing.guidance);
        return 1;
    }

    if !yes {
        print!("\nProceed with download and placement? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => {
                eprintln!("error: confirmation required — pass --yes to proceed");
                return 1;
            }
            Ok(_) => {
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("cancelled.");
                    return 1;
                }
            }
            Err(e) => {
                eprintln!("error reading confirmation: {e}");
                return 1;
            }
        }
    }

    let engine_outcome = match ensure_engine_installed(&client, &cfg, &plan, site.as_ref()).await {
        Ok(EngineEnsureOutcome::GuidanceRequired { info }) => {
            eprintln!("\nerror: {}", info.guidance);
            return 1;
        }
        Ok(other) => other,
        Err(e) => {
            eprintln!("\nerror: {e}");
            return 1;
        }
    };

    match &engine_outcome {
        EngineEnsureOutcome::AlreadyPresent {
            engine,
            location,
            path,
        } => {
            if let Some(p) = path {
                println!("engine:   {engine} ready at {} ({location})", p.display());
            } else {
                println!("engine:   {engine} ready ({location})");
            }
        }
        EngineEnsureOutcome::Installed { engine, path } => {
            println!("engine:   installed {engine} -> {}", path.display());
        }
        EngineEnsureOutcome::GuidanceRequired { info } => {
            eprintln!("error: {}", info.guidance);
            return 1;
        }
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DownloadProgress>();
    let is_tty = std::io::stdout().is_terminal();
    let printer = tokio::spawn(async move {
        let mut last_pct: Option<u64> = None;
        while let Some(p) = rx.recv().await {
            let pct = p
                .downloaded_bytes
                .saturating_mul(100)
                .checked_div(p.total_bytes)
                .unwrap_or(0)
                .min(100);
            let rate = if p.bytes_per_sec > 0.0 {
                format!(" ({}/s)", format_bytes(p.bytes_per_sec as u64))
            } else {
                String::new()
            };
            let line = format!(
                "[{:>3}%] {} {} / {}{rate} [{}]",
                pct,
                p.file,
                format_bytes(p.downloaded_bytes),
                format_bytes(p.total_bytes),
                p.status
            );
            if is_tty {
                print!("\r{line:<78}");
                let _ = std::io::stdout().flush();
            } else if last_pct != Some(pct) || matches!(p.status, DownloadStatus::Completed | DownloadStatus::Verifying) {
                println!("{line}");
                last_pct = Some(pct);
            }
        }
        if is_tty {
            println!();
        }
    });

    let download = match download_plan_weights(&client, &cfg, &plan, Some(tx)).await {
        Ok(d) => {
            let _ = printer.await;
            d
        }
        Err(e) => {
            let _ = printer.await;
            eprintln!("error: {e}");
            return 1;
        }
    };

    println!(
        "downloaded {} -> {}",
        format_bytes(download.total_bytes),
        download.dest_path.display()
    );

    let (router_port, controller_port, _) = cluster_ports(Some(&cluster_path));
    let engine_binary = match engine_outcome {
        EngineEnsureOutcome::Installed { path, .. } => Some(path),
        EngineEnsureOutcome::AlreadyPresent { path, .. } => path,
        EngineEnsureOutcome::GuidanceRequired { .. } => None,
    };
    let apply_opts = ApplyOptions {
        render: true,
        rendered_dir: None,
        controller_url: port_in_use(controller_port)
            .then(|| format!("http://127.0.0.1:{controller_port}")),
        router_url: port_in_use(router_port)
            .then(|| format!("http://127.0.0.1:{router_port}")),
        supervised_port: None,
        engine_binary,
        start_supervised_if_no_controller: true,
        load_wait_ms: 90_000,
    };

    if site.is_none() && !cluster_path.exists() {
        plan.estimated_memory_gb = download.actual_memory_gb;
        plan.context = download.actual_context;
        if let Err(e) = init_minimal_cluster_for_plan(&cfg, &plan, &cluster_path, &apply_opts) {
            eprintln!("error initializing cluster: {e}");
            return 1;
        }
    }

    let placement = match place_and_apply(&cfg, &plan, &download, &cluster_path, &apply_opts).await
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error placing model: {e}");
            return 1;
        }
    };
    print_change(placement.change.clone(), Apply::Restart);
    if placement.controller_reloaded {
        println!("reloaded controller");
    }
    if placement.router_reloaded {
        println!("reloaded router");
    }
    if crate::proc::owned("cuttle-litellm") {
        println!("note: run `cuttle apply` so litellm picks up the new model route");
    }

    if no_verify {
        return 0;
    }

    let updated_site = match load_and_validate(&cluster_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error reading updated cluster: {e}");
            return 1;
        }
    };
    match load_and_verify(&client, &plan, &placement, &updated_site, &apply_opts).await {
        Ok(v) if v.completion_ok => {
            let preview = v.response_preview.as_deref().unwrap_or("ok");
            println!(
                "verified: {} ({}ms) -> {:?}",
                v.endpoint, v.latency_ms, preview
            );
            0
        }
        Ok(v) => {
            eprintln!(
                "verify failed ({}): {}",
                v.endpoint,
                v.error.unwrap_or_else(|| "unknown verification failure".into())
            );
            1
        }
        Err(e) => {
            eprintln!("verify failed: {e}");
            1
        }
    }
}

fn cmd_node(cmd: NodeCmd) -> i32 {
    let cluster = resolve_cluster_path();
    if cluster.is_none() && !matches!(cmd, NodeCmd::Add) {
        eprintln!("error: no cluster.yaml here and none recorded.");
        return 1;
    }

    match cmd {
        NodeCmd::Add => {
            if cluster.is_none() {
                eprintln!("error: no cluster to enroll into — run `cuttle up --init` first.");
                return 1;
            }
            match issue_join_token(600) {
                Ok(token) => {
                    let base = advertise_base();
                    println!("enroll the new machine with one command:");
                    println!();
                    println!("  cuttle agent join {base}:8099 --token {token} --name <node-name>");
                    println!();
                    println!("the token is single-use and expires in 10 minutes.");
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        NodeCmd::Ls => {
            let c = cluster.unwrap();
            let site = match load_and_validate(&c) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            println!("cluster: {}", c.display());
            if let Some(hosts) = site.hosts_map() {
                for (k, v) in hosts {
                    let Some(name) = k.as_str() else { continue };
                    let os = v.get("os").and_then(|x| x.as_str()).unwrap_or("?");
                    let mem = v
                        .get("memory_gb")
                        .and_then(|x| x.as_f64())
                        .map(|m| {
                            if m.fract().abs() < 1e-9 {
                                format!("{}", m as i64)
                            } else {
                                format!("{m}")
                            }
                        })
                        .unwrap_or_else(|| "?".into());
                    let tag = v
                        .get("labels")
                        .and_then(|l| l.as_mapping())
                        .filter(|m| !m.is_empty())
                        .map(|m| {
                            let pairs: Vec<String> = m
                                .iter()
                                .filter_map(|(lk, lv)| {
                                    Some(format!("{}={}", lk.as_str()?, lv.as_str()?))
                                })
                                .collect();
                            format!(" · {}", pairs.join(", "))
                        })
                        .unwrap_or_default();
                    println!("  {name:<16} {os:<8} {mem} GB{tag}");
                }
            }
            0
        }
        NodeCmd::Remove { name } => {
            let c = cluster.unwrap();
            match remove_node(&c, &name) {
                Ok(()) => {
                    println!("removed {name} (agent token is void; the machine keeps its slice)");
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
    }
}

pub fn open_in_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open").arg(url).spawn()?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported OS for browser launch",
    ))
}

pub fn gateway_urls(docs: bool, explicit: Option<PathBuf>) -> (String, String) {
    let cluster = explicit.or_else(resolve_cluster_path);
    let (router_port, _, _) = cluster_ports(cluster.as_deref());
    let path = if docs { "docs" } else { "ui/" };
    (
        format!("http://127.0.0.1:{router_port}/{path}"),
        format!("http://127.0.0.1:{router_port}/v1"),
    )
}

fn browser_suppressed(no_open: bool) -> bool {
    no_open
        || std::env::var("CUTTLE_NO_BROWSER")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        || std::path::Path::new("/.dockerenv").exists()
}

fn cmd_gateway(print: bool, docs: bool, explicit: Option<PathBuf>) -> i32 {
    let (url, api_base) = gateway_urls(docs, explicit);
    println!("gateway ui:  {url}");
    println!("api base:    {api_base}");
    if browser_suppressed(print) {
        return 0;
    }
    match open_in_browser(&url) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error launching browser for {url}: {e}");
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn cmd_dashboard(
    site: Option<PathBuf>,
    controller_url: Option<String>,
    litellm_url: Option<String>,
    router_url: Option<String>,
    host: String,
    port: u16,
    foreground: bool,
    no_open: bool,
    stop: bool,
) -> i32 {
    if stop {
        if crate::proc::stop("cuttle-dashboard", Duration::from_secs(5)) {
            println!("stopped cuttle-dashboard");
        } else {
            println!("cuttle-dashboard not running");
        }
        return 0;
    }

    let resolved_site = site.or_else(resolve_cluster_path);
    let (router_port, controller_port, _) = cluster_ports(resolved_site.as_deref());
    let controller_url = controller_url.unwrap_or_else(|| format!("http://127.0.0.1:{controller_port}"));
    let router_url = router_url.unwrap_or_else(|| format!("http://127.0.0.1:{router_port}"));
    let litellm_url = litellm_url.unwrap_or_else(|| router_url.clone());

    let connect_host = if host == "0.0.0.0" || host == "::" {
        "127.0.0.1"
    } else {
        host.as_str()
    };
    let url = format!("http://{connect_host}:{port}");
    let suppress = browser_suppressed(no_open);
    let run_fg = foreground || std::path::Path::new("/.dockerenv").exists() || host == "0.0.0.0";

    if run_fg {
        let open_url = (!suppress).then(|| url.clone());
        let hook = move || {
            if let Some(u) = open_url {
                if let Err(e) = open_in_browser(&u) {
                    eprintln!("warning: could not open browser for {u}: {e}");
                }
            }
        };
        if let Err(e) = run_dashboard_with_hook(
            &controller_url,
            &litellm_url,
            &router_url,
            resolved_site,
            &host,
            port,
            Some(hook),
        )
        .await
        {
            eprintln!("error: {e}");
            return 1;
        }
        return 0;
    }

    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(800))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let probe_url = format!("{url}/api/state");
    let already_up = client
        .get(&probe_url)
        .send()
        .await
        .is_ok_and(|r| r.status().is_success());

    if !already_up {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "cuttle".to_string());
        let mut argv = vec![
            exe,
            "dashboard".to_string(),
            "--foreground".to_string(),
            "--no-open".to_string(),
            "--controller-url".to_string(),
            controller_url,
            "--litellm-url".to_string(),
            litellm_url,
            "--router-url".to_string(),
            router_url,
            "--host".to_string(),
            host.clone(),
            "--port".to_string(),
            port.to_string(),
        ];
        if let Some(ref sp) = resolved_site {
            argv.push("--site".to_string());
            argv.push(sp.to_string_lossy().into_owned());
        }
        if let Err(e) = crate::proc::spawn("cuttle-dashboard", &argv, None) {
            eprintln!("error starting dashboard: {e}");
            return 1;
        }
        let mut ready = false;
        for _ in 0..40 {
            if client
                .get(&probe_url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                ready = true;
                break;
            }
            if !crate::proc::running("cuttle-dashboard") {
                let tail = crate::proc::log_tail("cuttle-dashboard", 400);
                eprintln!("dashboard exited prematurely: {tail}");
                return 1;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !ready {
            eprintln!("error: dashboard did not become ready at {url} within 4s");
            return 1;
        }
    }

    println!("dashboard:  {url}");
    if let Some(ref sp) = resolved_site {
        println!("site:       {}", sp.display());
    }
    if suppress {
        return 0;
    }
    match open_in_browser(&url) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error launching browser for {url}: {e}");
            1
        }
    }
}

/// Cloud-only starter used by `cuttle up --init --cloud`.
const CLOUD_ONLY: &str = include_str!("../examples/cloud-only/cluster.yaml");

/// True when the current directory is inside a git worktree. Used so
/// `up --init` writes `./cluster.yaml` in a config repo rather than the
/// per-user default.
fn in_git_worktree() -> bool {
    let mut dir = match std::env::current_dir() {
        Ok(d) => d,
        Err(_) => return false,
    };
    loop {
        if dir.join(".git").exists() {
            return true;
        }
        if !dir.pop() {
            return false;
        }
    }
}

fn site_or_default(explicit: Option<PathBuf>) -> Result<PathBuf, String> {    explicit.or_else(resolve_cluster_path).ok_or_else(|| {
        format!(
            "no cluster.yaml found — run `cuttle up --init` (it creates {})",
            default_cluster_path().display()
        )
    })
}

fn print_no_engines() {
    eprintln!("No inference engine detected on this machine.");
    eprintln!();
    eprintln!("Install one, then re-run `cuttle up --init`:");
    eprintln!("  Ollama      brew install ollama   (or https://ollama.com/download)");
    eprintln!("  llama.cpp   cuttle engine install");
    eprintln!("  LM Studio   https://lmstudio.ai   (start its local server)");
    eprintln!();
    eprintln!("No local engines at all? Use a cloud-only cluster:");
    eprintln!("  cuttle up --init --cloud          (needs OPENAI_API_KEY)");
}
