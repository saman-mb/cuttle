use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::Duration;

use crate::agent::{
    agent_service_status, default_node_name, ensure_dialback_listener, generate_agent_token,
    install_agent_service, join_with_agent_token, load_enrollment_for_status, load_node_enrollment,
    resolve_agent_run_config, run_agent, save_node_enrollment, save_slice, uninstall_agent_service,
    NodeEnrollment, DEFAULT_AGENT_HOST,
};
use crate::apply::apply_rendered_cluster;
use crate::controller::{build_config, run_server, Controller};
use crate::cluster_edit::{
    add_host, add_model, apply_yaml_value, remove_model, set_host_hardware, set_local_only,
    set_tier, Change,
};
use crate::daemon::{
    cluster_ports, default_children, default_cluster_path, ensure_litellm_installed, ensure_master_key,
    install_service, port_in_use,
    record_cluster_path, resolve_cluster_path, service_is_current, service_loaded, stop_service,
    uninstall_service, Daemon,
};
use crate::dashboard::run_dashboard_with_hook;
use crate::discovery::{
    normalize_coordinator_url, resolve_coordinator, validate_join_secret, DiscoveryConfig,
    DiscoveryMethod, DEFAULT_CONTROLLER_PORT,
};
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
use crate::netcheck;
use crate::nodes::{issue_join_code, probe_enrolled_nodes, remove_node, ProbeSyncResult};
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
        /// Do not start supervised engines
        #[arg(long)]
        no_engines: bool,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Stop the native stack (engines keep running)
    Down {
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Show daemon children, hosts, and backend health
    Status {
        #[arg(long)]
        cluster: Option<PathBuf>,
        /// Machine-readable output for agents and scripts
        #[arg(long)]
        json: bool,
        /// Fetch status from the enrolled coordinator even if a local cluster.yaml exists
        #[arg(long)]
        remote: bool,
        /// Fetch status from a specific coordinator URL (e.g. http://10.0.0.30:8099)
        #[arg(long)]
        coordinator: Option<String>,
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
    /// Join a cluster using a short pairing code (zero-IP discovery)
    Join {
        /// Short pairing code from `cuttle node add` (or legacy join token)
        code: String,
        /// Node name in the cluster (defaults to local hostname)
        #[arg(long)]
        name: Option<String>,
        /// Local agent port for coordinator dial-back
        #[arg(long, default_value_t = 8100)]
        port: u16,
        /// Explicit coordinator URL (skips discovery)
        #[arg(long)]
        coordinator: Option<String>,
        /// Local bind host for the dial-back listener
        #[arg(long, default_value = "0.0.0.0")]
        host: String,
        /// Do not interactively prompt for a URL if discovery finds nothing
        #[arg(long)]
        no_prompt: bool,
        /// Only enroll; skip installing and starting the agent service
        #[arg(long)]
        no_service: bool,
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
    /// Manage the gateway master key (~/.cuttle/master.key)
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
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
    Doctor {
        site: Option<PathBuf>,
        /// Machine-readable JSON output ({all_ok, rows}) for agents and scripts
        #[arg(long)]
        json: bool,
    },
    /// Diagnose why a cluster peer or port is unreachable in plain language
    Netcheck {
        /// Target host, IP, host:port, or URL (omit to check configured cluster hosts or enrolled coordinator)
        target: Option<String>,
        /// Port to check when target omits a port (default: 8099)
        #[arg(long)]
        port: Option<u16>,
        /// Path to cluster.yaml when checking configured hosts
        #[arg(long)]
        cluster: Option<PathBuf>,
        /// Per-probe timeout in milliseconds
        #[arg(long, default_value_t = netcheck::DEFAULT_TIMEOUT_MS)]
        timeout_ms: u64,
        /// Machine-readable JSON output for agents and scripts
        #[arg(long)]
        json: bool,
    },
    /// Run the lifecycle controller (normally started by cuttled)
    Controller {
        #[arg(long)]
        site: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, default_value = "0.0.0.0")]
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
    /// Replay prompts through the router and diff tier decisions (issue #20)
    ///
    /// ROUTING FILE FORMAT (prompts.yaml): a `prompts:` list (or a bare list)
    /// of entries, each `{prompt: <text>, expect: {tier: <trivial|normal|heavy|extreme>, model: <name>?}}`.
    /// `expect.tier` and `expect.model` are both optional; `tier` mismatches
    /// always fail the row, `model` mismatches fail only when `expect.model`
    /// is given. Each prompt is replayed through the same in-process
    /// classification `cuttle route --prompt` uses — no server is started and
    /// no new weights are loaded. Exits non-zero when any prompt regresses.
    ///
    /// Example:
    ///   prompts:
    ///     - prompt: fix a failing rust test
    ///       expect: {tier: trivial}
    ///     - prompt: design a distributed scheduler
    ///       expect: {tier: extreme, model: qwen3:14b}
    Eval {
        /// Path to the prompts file (YAML)
        prompts: PathBuf,
        /// Path to cluster.yaml
        #[arg(long)]
        site: Option<PathBuf>,
        #[arg(long, default_value = "http://127.0.0.1:4000")]
        litellm: String,
        /// Machine-readable JSON output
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
        /// Start in the radial swarm colony view (toggle with s)
        #[arg(short = 's', long)]
        swarm: bool,
        /// Coordinator URL to query when running the console from a worker
        /// node (e.g. http://10.0.0.30:8099). Ports still come from cluster.yaml.
        #[arg(long)]
        coordinator: Option<String>,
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
pub enum KeyCmd {
    /// Generate a new master key into ~/.cuttle/master.key (mode 0600)
    Rotate,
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
        /// Print the raw controller JSON payload instead of the human summary
        #[arg(long)]
        json: bool,
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
    /// Unload a model (refuses with 409 while requests are live unless --force)
    Unload {
        name: String,
        #[arg(long)]
        force: bool,
        /// Print the raw controller JSON payload instead of the human summary
        #[arg(long)]
        json: bool,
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
        /// Cloud model (no placements): writes cloud: true + cloud_params
        #[arg(
            long,
            requires = "api_base",
            conflicts_with_all = [
                "host",
                "backend",
                "engine",
                "model_file",
                "memory_gb",
                "context",
                "quant",
                "embedding",
            ]
        )]
        cloud: bool,
        /// Cloud API base URL (required with --cloud)
        #[arg(long, requires = "cloud")]
        api_base: Option<String>,
        /// Env var name holding the cloud API key (the name is stored, never the key)
        #[arg(long, requires = "cloud")]
        api_key_env: Option<String>,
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
    /// Install (or remove) the login autostart for a non-supervised local engine
    Autostart {
        /// host/backend pair (e.g. studio/omlx), or a bare backend for the local host
        target: String,
        /// Remove the login item instead of installing it
        #[arg(long)]
        remove: bool,
        /// Path to cluster.yaml
        #[arg(long)]
        cluster: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum NodeCmd {
    /// Issue a short pairing code and single-use join token
    Add {
        /// Pairing code lifetime in seconds
        #[arg(long, default_value_t = 600)]
        ttl: i64,
        /// Path to cluster.yaml
        #[arg(long)]
        cluster: Option<PathBuf>,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// List nodes (hosts) in the cluster
    Ls,
    /// Remove a node from cluster.yaml
    Remove { name: String },
    /// Re-probe enrolled node agents for running engines (including odd ports)
    Probe {
        /// Optional node name to probe (defaults to all enrolled nodes)
        name: Option<String>,
        #[arg(long)]
        cluster: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum AgentServiceCmd {
    /// Install and start the cuttle-agent user service (launchd/systemd)
    Install {
        /// Agent auth token to persist in ~/.cuttle/agent/node.json
        #[arg(long)]
        token: Option<String>,
        /// Bind address to persist (defaults to ~/.cuttle/agent/node.json or 0.0.0.0)
        #[arg(long)]
        host: Option<String>,
        /// Bind port to persist (defaults to ~/.cuttle/agent/node.json or 8100)
        #[arg(long)]
        port: Option<u16>,
    },
    /// Stop and remove the cuttle-agent user service
    Uninstall,
    /// Show whether the cuttle-agent user service is installed and running
    Status {
        #[arg(long)]
        json: bool,
    },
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
    /// Run the agent service in the foreground
    Run {
        /// Agent auth token (defaults to ~/.cuttle/agent/node.json or CUTTLE_AGENT_TOKEN)
        #[arg(long)]
        token: Option<String>,
        /// Bind address (defaults to ~/.cuttle/agent/node.json or 0.0.0.0)
        #[arg(long)]
        host: Option<String>,
        /// Bind port (defaults to ~/.cuttle/agent/node.json or 8100)
        #[arg(long)]
        port: Option<u16>,
    },
    /// Manage the persistent agent user service (launchd/systemd)
    Service {
        #[command(subcommand)]
        cmd: AgentServiceCmd,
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
    #[value(alias = "claude-code")]
    Claude,
    Codex,
    All,
}

#[derive(Subcommand)]
pub enum HarnessCmd {
    /// Configure detected harnesses (or one named target)
    Install {
        /// pi, opencode, claude, codex, or all (default: all detected)
        #[arg(value_enum, ignore_case = true)]
        target: Option<HarnessTarget>,
        #[arg(long)]
        site: Option<PathBuf>,
        #[arg(long)]
        pi_agent_dir: Option<PathBuf>,
        #[arg(long)]
        claude_settings: Option<PathBuf>,
        #[arg(long)]
        codex_config: Option<PathBuf>,
        #[arg(long)]
        no_set_default: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove one harness integration (or all)
    Uninstall {
        /// pi, opencode, claude, codex, or all (default: all)
        #[arg(value_enum, ignore_case = true)]
        target: Option<HarnessTarget>,
        #[arg(long)]
        pi_agent_dir: Option<PathBuf>,
        #[arg(long)]
        claude_settings: Option<PathBuf>,
        #[arg(long)]
        codex_config: Option<PathBuf>,
    },
    /// Show which harnesses are detected and configured
    Status {
        #[arg(long)]
        site: Option<PathBuf>,
    },
    /// Re-point detected harness configs to the current gateway (port, key,
    /// URL) without touching user model choices (issue #69)
    Sync {
        /// cluster.yaml
        #[arg(long)]
        site: Option<PathBuf>,
        /// Print what would change; write nothing
        #[arg(long)]
        dry_run: bool,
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
            no_engines,
            cluster,
        } => cmd_up(init, cloud, no_daemon, doctor, dry_run, no_engines, cluster).await,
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
        Commands::Status {
            cluster,
            json,
            remote,
            coordinator,
        } => cmd_status(cluster, json, remote, coordinator).await,
        Commands::Model { cmd } => match cmd {
            ModelCmd::Load {
                name,
                wait_ms,
                json,
                cluster,
            } => cmd_model_op(Op::Ensure, &name, wait_ms, json, cluster).await,
            ModelCmd::Unload {
                name,
                force,
                json,
                cluster,
            } => {
                cmd_model_op(
                    if force { Op::ForceUnload } else { Op::Unload },
                    &name,
                    None,
                    json,
                    cluster,
                )
                .await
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
                cloud,
                api_base,
                api_key_env,
                cluster,
            } => {
                let resolved_model_id = model_id.clone().unwrap_or_else(|| name.clone());
                if cloud {
                    // clap guarantees --api-base is present with --cloud.
                    let Some(api_base) = api_base else {
                        eprintln!("error: --cloud requires --api-base <url>");
                        return 1;
                    };
                    cmd_model_add_cloud(
                        &name,
                        &resolved_model_id,
                        &api_base,
                        api_key_env.as_deref(),
                        tier.as_deref(),
                        cluster,
                    )
                } else {
                    cmd_model_add(
                        &name,
                        host.as_deref(),
                        backend.as_deref(),
                        engine.as_deref(),
                        &resolved_model_id,
                        memory_gb,
                        context,
                        model_file.as_deref(),
                        quant.as_deref(),
                        tier.as_deref(),
                        embedding,
                        cluster,
                    )
                }
            }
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
            EngineCmd::Autostart {
                target,
                remove,
                cluster,
            } => crate::engine_autostart::run(&target, remove, cluster.as_deref()),
        },
        Commands::Node { cmd } => cmd_node(cmd).await,
        Commands::Join {
            code,
            name,
            port,
            coordinator,
            host,
            no_prompt,
            no_service,
        } => cmd_join(&code, name, port, coordinator, &host, no_prompt, no_service).await,
        Commands::Agent { cmd } => match cmd {
            AgentCmd::Join {
                coordinator,
                token,
                name,
                port,
            } => {
                let normalized_url = normalize_coordinator_url(&coordinator, DEFAULT_CONTROLLER_PORT)
                    .unwrap_or_else(|_| coordinator.trim_end_matches('/').to_string());
                match join_with_agent_token(&normalized_url, &token, &name, port, Some(&token)).await
                {
                    Ok((200, payload, advertise))
                        if payload.get("slice").is_some_and(|s| !s.is_null()) =>
                    {
                        if let Err(e) = save_slice(&payload["slice"]) {
                            eprintln!("error saving slice: {e}");
                            return 1;
                        }
                        let node_name = payload
                            .get("node")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&name)
                            .to_string();
                        let enrollment = NodeEnrollment {
                            coordinator_url: normalized_url,
                            node_name: node_name.clone(),
                            agent_token: token.clone(),
                            agent_host: DEFAULT_AGENT_HOST.to_string(),
                            agent_port: port,
                            advertise_url: Some(advertise),
                            discovery_method: Some(DiscoveryMethod::Explicit.as_str().to_string()),
                            joined_at: Some(chrono::Utc::now().to_rfc3339()),
                        };
                        if let Err(e) = save_node_enrollment(&enrollment) {
                            eprintln!("error saving enrollment state: {e}");
                            return 1;
                        }
                        println!(
                            "enrolled as {node_name} — slice saved to ~/.cuttle/agent/slice.json"
                        );
                        announce_join_handshake(&payload).await;
                        println!("next: run the agent service:  cuttle agent run --token {token}");
                        0
                    }
                    Ok((code, payload, _)) => {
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
                }
            }
            AgentCmd::Run { token, host, port } => {
                match resolve_agent_run_config(token.as_deref(), host.as_deref(), port) {
                    Ok((tok, h, p)) => match run_agent(&tok, &h, p).await {
                        Ok(()) => 0,
                        Err(e) => {
                            eprintln!("error: {e}");
                            1
                        }
                    },
                    Err(e) => {
                        eprintln!("error: {e}");
                        1
                    }
                }
            }
            AgentCmd::Service { cmd } => match cmd {
                AgentServiceCmd::Install { token, host, port } => {
                    match install_agent_service(token.as_deref(), host.as_deref(), port) {
                        Ok(rc) => rc,
                        Err(e) => {
                            eprintln!("error: {e}");
                            1
                        }
                    }
                }
                AgentServiceCmd::Uninstall => match uninstall_agent_service() {
                    Ok(rc) => rc,
                    Err(e) => {
                        eprintln!("error: {e}");
                        1
                    }
                },
                AgentServiceCmd::Status { json } => {
                    let st = agent_service_status(true);
                    if json {
                        if let Ok(text) = serde_json::to_string_pretty(&st) {
                            println!("{text}");
                        }
                        return if st.installed || st.reachable { 0 } else { 1 };
                    }
                    println!(
                        "cuttle-agent service: {}",
                        if st.loaded {
                            "running"
                        } else if st.installed {
                            "installed (not loaded)"
                        } else {
                            "not installed"
                        }
                    );
                    println!("  unit:        {}", st.unit_path);
                    println!(
                        "  listen:      {}:{} ({})",
                        st.host,
                        st.port,
                        if st.reachable {
                            "reachable"
                        } else {
                            "not listening"
                        }
                    );
                    println!(
                        "  token:       {}",
                        if st.token_configured {
                            "configured (~/.cuttle/agent/node.json)"
                        } else {
                            "not configured"
                        }
                    );
                    if let Some(ref node) = st.node_name {
                        println!("  node:        {node}");
                    }
                    if let Some(ref coord) = st.coordinator_url {
                        println!("  coordinator: {coord}");
                    }
                    if st.installed || st.reachable {
                        0
                    } else {
                        1
                    }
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
        Commands::Key { cmd } => match cmd {
            KeyCmd::Rotate => cmd_key_rotate(),
        },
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
        Commands::Doctor { site, json } => {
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
            if json {
                println!("{}", crate::doctor::format_rows_json(&rows, ok));
            } else {
                print_report(&rows);
            }
            if ok { 0 } else { 1 }
        }
        Commands::Netcheck {
            target,
            port,
            cluster,
            timeout_ms,
            json,
        } => cmd_netcheck(target, port, cluster, timeout_ms, json).await,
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
        Commands::Eval {
            prompts,
            site,
            litellm,
            json,
        } => {
            let text = match std::fs::read_to_string(&prompts) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("error: cannot read {}: {e}", prompts.display());
                    return 1;
                }
            };
            let entries = match parse_eval_file(&text) {
                Ok(entries) => entries,
                Err(e) => {
                    eprintln!("error: invalid {}: {e}", prompts.display());
                    return 1;
                }
            };
            if entries.is_empty() {
                eprintln!("error: {} contains no prompts", prompts.display());
                return 1;
            }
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
            // Same in-process classification path as `cuttle route --prompt`.
            let r = RouterService::new(cfg, litellm, 4000);
            let mut rows = Vec::with_capacity(entries.len());
            for entry in &entries {
                let result = r.route(&entry.prompt).await;
                rows.push(eval_check(entry, &result));
            }
            if json {
                println!("{}", eval_render_json(&rows));
            } else {
                print!("{}", eval_render_table(&rows));
            }
            eval_exit_code(&rows)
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
        Commands::Top {
            plain,
            metrics,
            swarm,
            coordinator,
        } => {
            let res = if plain {
                print_plain(coordinator.as_deref()).await
            } else {
                run_top_with_options(metrics, swarm, coordinator.as_deref()).await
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
                claude_settings,
                codex_config,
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
                let want_claude =
                    matches!(target, HarnessTarget::All | HarnessTarget::Claude);
                let want_codex =
                    matches!(target, HarnessTarget::All | HarnessTarget::Codex);
                let pi_present = pi_agent_dir.is_some()
                    || crate::proc::home_dir().join(".pi").join("agent").exists();
                let opencode_present = crate::harness::opencode::detected();
                let claude_present =
                    claude_settings.is_some() || crate::harness::claude::detected();
                let codex_present =
                    codex_config.is_some() || crate::harness::codex::detected();
                let mut installed_any = false;
                let mut changed_any = false;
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
                            changed_any = true;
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
                            changed_any = true;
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

                if want_claude && claude_present {
                    match crate::harness::claude::install(&s, claude_settings.as_deref(), dry_run) {
                        Ok(res) => {
                            for a in res.actions {
                                println!("{a}");
                            }
                            for b in res.backups {
                                println!("backup {}", b.display());
                            }
                            println!("claude    {}  (model: auto)", res.url);
                            installed_any = true;
                            if res.changed {
                                changed_any = true;
                            }
                        }
                        Err(e) => {
                            eprintln!("error: claude: {e}");
                            code = 1;
                        }
                    }
                } else if target == HarnessTarget::Claude {
                    eprintln!(
                        "error: Claude Code not detected (~/.claude missing and 'claude' not on PATH); pass --claude-settings"
                    );
                    code = 1;
                }

                if want_codex && codex_present {
                    match crate::harness::codex::install(&s, codex_config.as_deref(), dry_run) {
                        Ok(res) => {
                            for a in res.actions {
                                println!("{a}");
                            }
                            for b in res.backups {
                                println!("backup {}", b.display());
                            }
                            println!(
                                "codex     {}  (provider: {}, model: auto)",
                                res.url,
                                crate::harness::codex::PROVIDER_NAME
                            );
                            installed_any = true;
                            if res.changed {
                                changed_any = true;
                            }
                        }
                        Err(e) => {
                            eprintln!("error: codex: {e}");
                            code = 1;
                        }
                    }
                } else if target == HarnessTarget::Codex {
                    eprintln!(
                        "error: Codex not detected (~/.codex missing and 'codex' not on PATH); pass --codex-config"
                    );
                    code = 1;
                }

                if !installed_any && code == 0 {
                    println!("no harness detected — nothing to configure");
                }

                let port = crate::harness::gateway_port(&s);
                let base = crate::harness::gateway_base_url(&s);
                let key = crate::schema::resolve_master_key(Some(&s.path))
                    .ok()
                    .map(|k| k.key);
                match crate::harness::verify_gateway(&base, key.as_deref()).await {
                    crate::harness::GatewayCheck::Ok { .. } => {
                        println!("verified  gateway :{port} answers (model: auto)");
                    }
                    crate::harness::GatewayCheck::AuthRejected { status, .. } => {
                        println!(
                            "warning   gateway :{port} rejected the key (HTTP {status}) — check the master key (CUTTLE_MASTER_KEY, ~/.cuttle/master.key, or gateway.master_key in cluster.yaml)"
                        );
                    }
                    crate::harness::GatewayCheck::HttpError { status, .. } => {
                        println!("warning   gateway :{port} returned HTTP {status}");
                    }
                    crate::harness::GatewayCheck::Unreachable { .. } => {
                        println!(
                            "note      gateway :{port} is not answering yet — run `cuttle up`"
                        );
                    }
                }
                if changed_any && !dry_run && code == 0 {
                    println!("restart the harness to pick up the provider");
                }
                code
            }
            HarnessCmd::Uninstall {
                target,
                pi_agent_dir,
                claude_settings,
                codex_config,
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
                if matches!(target, HarnessTarget::All | HarnessTarget::Claude) {
                    match crate::harness::claude::uninstall(claude_settings.as_deref()) {
                        Ok(true) => println!("claude: cuttle env removed"),
                        Ok(false) => println!("claude: nothing to uninstall"),
                        Err(e) => {
                            eprintln!("error: claude: {e}");
                            code = 1;
                        }
                    }
                }
                if matches!(target, HarnessTarget::All | HarnessTarget::Codex) {
                    match crate::harness::codex::uninstall(codex_config.as_deref()) {
                        Ok(true) => println!("codex: provider removed"),
                        Ok(false) => println!("codex: nothing to uninstall"),
                        Err(e) => {
                            eprintln!("error: codex: {e}");
                            code = 1;
                        }
                    }
                }
                code
            }
            HarnessCmd::Sync { site, dry_run } => {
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
                harness_sync(&s, dry_run)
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
                let pi_dir = crate::proc::home_dir().join(".pi").join("agent");
                let pi_present = pi_dir.exists();
                let pi_configured = pi_dir.join("cuttle-router.json").exists()
                    && pi_dir
                        .join("extensions")
                        .join("cuttle-router.ts")
                        .exists();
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
                let claude_present = crate::harness::claude::detected();
                let claude_configured = crate::harness::claude::is_configured(&s, None);
                let codex_present = crate::harness::codex::detected();
                let codex_configured = crate::harness::codex::is_configured(&s, None);
                println!(
                    "pi        {}",
                    if pi_configured {
                        "configured"
                    } else if pi_present {
                        "detected, not configured"
                    } else {
                        "not detected"
                    }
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
                println!(
                    "claude    {}",
                    if claude_configured {
                        "configured"
                    } else if claude_present {
                        "detected, not configured"
                    } else {
                        "not detected"
                    }
                );
                println!(
                    "codex     {}",
                    if codex_configured {
                        "configured"
                    } else if codex_present {
                        "detected, not configured"
                    } else {
                        "not detected"
                    }
                );
                println!(
                    "gateway   {}  (model: auto)",
                    crate::harness::gateway_v1_url(&s)
                );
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
    no_engines: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    let cluster_path = explicit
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

    // Issue #58: first-run LiteLLM. Print the exact install command, run it
    // via uv when litellm is missing, then build the children against the
    // freshly resolved binary. CUTTLE_NO_AUTO_INSTALL=1 keeps the hard error.
    if let Err(e) = ensure_litellm_installed() {
        eprintln!("error: {e}");
        return 1;
    }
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

    // Issue #38: engines are detached processes, so a daemon restart does not
    // bring them back. Start every stopped supervised engine now.
    let rendered_config = std::fs::read_to_string(out.join("controller.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(serde_json::json!({}));
    let ctl = crate::controller::runtime::Controller::new(rendered_config);
    if no_engines {
        println!("  engines: skipped (--no-engines)");
    } else {
        let engines = ctl.start_supervised_backends().await;
        for line in &engines {
            println!("  engine:   {line}");
        }
    }

    for c in crate::cache_guard::enforce_engine_cache_caps(&site, true).await {
        if c.updated {
            println!("  cache cap  {}: {}", c.name, c.detail);
        }
    }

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

async fn cmd_status(
    explicit: Option<PathBuf>,
    json_out: bool,
    remote: bool,
    coordinator: Option<String>,
) -> i32 {
    if let Some(coord_url) = coordinator {
        let enrollment = load_enrollment_for_status();
        let queried_from = enrollment
            .as_ref()
            .map(|e| e.node_name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(crate::status::short_hostname);
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("status client");
        return match crate::status::fetch_coordinator_status(
            &client,
            &coord_url,
            &queried_from,
            "direct",
        )
        .await
        {
            Ok(snap) => {
                print_status(&snap, json_out);
                0
            }
            Err(err) => {
                eprintln!("{err}");
                1
            }
        };
    }

    if remote {
        let Some(enrollment) = load_enrollment_for_status() else {
            eprintln!(
                "error: this machine is not enrolled with a coordinator (~/.cuttle/agent/node.json missing).\n\
                 run `cuttle join <code>` to enroll, or pass --coordinator <url>"
            );
            return 1;
        };
        return match crate::status::fetch_worker_status(&enrollment).await {
            Ok(snap) => {
                print_status(&snap, json_out);
                0
            }
            Err(err) => {
                eprintln!("{err}");
                1
            }
        };
    }

    if let Some(cluster) = explicit.or_else(resolve_cluster_path) {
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
        let snap = crate::status::build_local_status(&cluster, ctl);
        print_status(&snap, json_out);
        print_tps_priors(&cluster, json_out);
        return 0;
    }

    if let Some(enrollment) = load_enrollment_for_status() {
        return match crate::status::fetch_worker_status(&enrollment).await {
            Ok(snap) => {
                print_status(&snap, json_out);
                0
            }
            Err(err) => {
                eprintln!("{err}");
                1
            }
        };
    }

    eprintln!(
        "error: no cluster.yaml here and this machine is not enrolled as a worker.\n\
         run from your cluster directory, start one with `cuttle up --init`, or enroll with `cuttle join <code>`"
    );
    1
}

fn print_status(snap: &crate::status::StatusSnapshot, json_out: bool) {
    if json_out {
        let out = crate::status::render_status_json(snap);
        if let Ok(text) = serde_json::to_string_pretty(&out) {
            println!("{text}");
        }
    } else {
        println!("{}", crate::status::render_status_human(snap));
    }
}

/// Day-1 throughput priors (#28) ride along with `cuttle status` as a plain
/// section; `--json` stays a single document so scripted consumers keep parsing.
fn print_tps_priors(cluster: &Path, json_out: bool) {
    if json_out {
        return;
    }
    let stats = load_persisted_stats();
    let Ok(site) = load_site(cluster) else {
        return;
    };
    let priors = day1_tps_priors(&site, stats.as_ref(), DEFAULT_MIN_MEASURED_SAMPLES);
    if priors.is_empty() {
        return;
    }
    println!("  throughput priors:");
    for p in &priors {
        println!("    {:<20} {}/{:<12} {}", p.model, p.host, p.backend, p.summary);
    }
}

#[derive(Clone, Copy)]
enum Op {
    Ensure,
    Unload,
    ForceUnload,
}

/// Best-effort `host=count` pairs from the router's live-stream telemetry so
/// `cuttle model unload` can hand the controller the in-flight guard signal.
/// Returns None when the router is unreachable or reports nothing live; the
/// unload then proceeds without the guard, exactly as before.
async fn router_inflight_query(router_port: u16) -> Option<String> {
    let client = reqwest::Client::builder().no_proxy().build().ok()?;
    let resp = client
        .get(format!("http://127.0.0.1:{router_port}/telemetry"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .ok()?;
    let v: Value = resp.json().await.ok()?;
    let streams = v.get("active_streams")?.as_array()?;
    let mut counts: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
    for s in streams {
        let Some(node) = s.get("node").and_then(|n| n.as_str()) else {
            continue;
        };
        if node.is_empty() || node == "unknown" {
            continue;
        }
        *counts.entry(node).or_insert(0) += 1;
    }
    if counts.is_empty() {
        return None;
    }
    Some(
        counts
            .iter()
            .map(|(host, n)| format!("{host}={n}"))
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// Raw controller passthrough for `--json` output (issue #86: `--json` must
/// keep the pre-summary behaviour byte-for-byte). `None` only for an empty
/// body, matching the old "print nothing" case.
fn raw_controller_body(body: &str) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(body) {
        Ok(v) => serde_json::to_string_pretty(&v).ok(),
        Err(_) => Some(body.to_string()),
    }
}

/// `on <host> (<backend>)` suffix for a placement, from whichever fields the
/// controller payload happens to carry.
fn placement_suffix(payload: &Value) -> String {
    let host = payload.get("host").and_then(Value::as_str);
    let backend = payload.get("backend").and_then(Value::as_str);
    match (host, backend) {
        (Some(h), Some(b)) => format!(" on {h} ({b})"),
        (Some(h), None) => format!(" on {h}"),
        (None, Some(b)) => format!(" ({b})"),
        (None, None) => String::new(),
    }
}

fn payload_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

/// Human summary of the controller `/ensure` and `/unload` payloads
/// (issue #86: `model load`/`unload` printed raw JSON). A 202 `loading`
/// answer names the loading state, the wait budget (Retry-After header when
/// the controller sends one, else the `--wait-ms` the CLI asked for), and
/// points at `cuttle status` instead of dumping the body.
fn render_model_op_human(
    op: Op,
    http_status: u16,
    payload: &Value,
    wait_ms: Option<u64>,
    retry_after_ms: Option<u64>,
) -> String {
    let name = payload_str(payload, "model").unwrap_or("model");
    let state = payload_str(payload, "status");
    let error = payload_str(payload, "error");
    let mut lines: Vec<String> = Vec::new();
    match op {
        Op::Ensure => {
            let where_ = placement_suffix(payload);
            // 202 arrives with status "loading"; treat a missing status plus
            // HTTP 202 the same way.
            let loading = state == Some("loading") || (state.is_none() && http_status == 202);
            match state {
                Some("loaded") => {
                    lines.push(format!("loaded {name}{where_}"));
                    if let Some(pid) = payload.get("pid").and_then(Value::as_u64) {
                        lines.push(format!("  pid {pid}"));
                    }
                    if payload.get("evicted").and_then(Value::as_bool) == Some(true) {
                        lines.push("  evicted an idle model to free memory".to_string());
                    }
                    if payload.get("solo").and_then(Value::as_bool) == Some(true) {
                        lines.push("  running solo: over 60% of the host memory budget".to_string());
                    }
                }
                Some("cloud_or_unmanaged") => lines.push(format!(
                    "{name} is cloud-managed or has no local placement — nothing to load"
                )),
                Some("failed") => lines.push(format!(
                    "failed to load {name}{where_}: {}",
                    error.unwrap_or("engine failed during startup")
                )),
                Some("busy") => lines.push(format!(
                    "busy: {name}{where_} — {}",
                    error.unwrap_or("live requests are in flight")
                )),
                _ if loading => {
                    match retry_after_ms.or(wait_ms) {
                        Some(ms) => lines.push(format!(
                            "still loading {name}{where_} — the controller accepted the request but did not finish loading within the {ms} ms wait budget; check again with `cuttle status`"
                        )),
                        None => lines.push(format!(
                            "still loading {name}{where_} — the controller accepted the request and is loading in the background; check again with `cuttle status`"
                        )),
                    }
                }
                _ => match error {
                    Some(e) => lines.push(format!("cannot load {name}{where_}: {e}")),
                    None => lines.push(format!(
                        "load of {name}{where_} returned HTTP {http_status}"
                    )),
                },
            }
        }
        Op::Unload | Op::ForceUnload => {
            if state == Some("busy") || http_status == 409 {
                lines.push(format!(
                    "busy: cannot unload {name} — {}",
                    error.unwrap_or("live requests are in flight")
                ));
                lines.push("  retry with --force to drop live requests".to_string());
            } else if state == Some("unloaded") {
                lines.push(format!("unloaded {name}"));
                for p in payload.get("placements").and_then(Value::as_array).into_iter().flatten() {
                    let host = payload_str(p, "host").unwrap_or("?");
                    let backend = payload_str(p, "backend").unwrap_or("?");
                    lines.push(format!("  {host} ({backend})"));
                }
                for s in payload.get("skipped").and_then(Value::as_array).into_iter().flatten() {
                    let host = payload_str(s, "host").unwrap_or("?");
                    let backend = payload_str(s, "backend").unwrap_or("?");
                    let reason = payload_str(s, "reason").unwrap_or("not unloaded");
                    lines.push(format!("  skipped {host} ({backend}): {reason}"));
                }
                for e in payload.get("errors").and_then(Value::as_array).into_iter().flatten() {
                    let host = payload_str(e, "host").unwrap_or("?");
                    let backend = payload_str(e, "backend").unwrap_or("?");
                    let err = payload_str(e, "error").unwrap_or("unknown error");
                    lines.push(format!("  error on {host} ({backend}): {err}"));
                }
            } else if let Some(e) = error {
                lines.push(format!("cannot unload {name}: {e}"));
            } else {
                lines.push(format!("unload of {name} returned HTTP {http_status}"));
            }
        }
    }
    lines.join("\n")
}

async fn cmd_model_op(
    op: Op,
    name: &str,
    wait_ms: Option<u64>,
    json: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let (router_port, controller_port, _) = cluster_ports(Some(&cluster));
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
        Op::Unload => {
            let mut q = format!("/unload?model={}", urlencoding::encode(name));
            if let Some(inflight) = router_inflight_query(router_port).await {
                q.push_str("&inflight=");
                q.push_str(&urlencoding::encode(&inflight));
            }
            q
        }
        Op::ForceUnload => format!("/unload?model={}&force=true", urlencoding::encode(name)),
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
            // Retry-After is delta-seconds per HTTP; the CLI reports budgets in ms.
            let retry_after_ms = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|secs| secs.saturating_mul(1000));
            let body = resp.text().await.unwrap_or_default();
            if json {
                if let Some(out) = raw_controller_body(&body) {
                    println!("{out}");
                }
            } else if let Ok(v) = serde_json::from_str::<Value>(&body) {
                println!(
                    "{}",
                    render_model_op_human(op, status.as_u16(), &v, wait_ms, retry_after_ms)
                );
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
        gguf_path: match model_file {
            Some(raw) => {
                let p = PathBuf::from(raw);
                if !p.exists() {
                    eprintln!(
                        "error: --model-file {} does not exist on this machine",
                        p.display()
                    );
                    return 1;
                }
                Some(p)
            }
            None => None,
        },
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
            if let Some(note) = &change.model_file_note {
                println!("note: {note}");
            }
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

/// Build a `models.<name>` entry for a cloud model (issue #54): `cloud: true`
/// plus `cloud_params`. The schema requires `model` and `api_base` in
/// `cloud_params`; `api_key_env` is optional and stores only the env var name,
/// never key material.
fn build_cloud_model_entry(
    model_id: &str,
    api_base: &str,
    api_key_env: Option<&str>,
) -> serde_yaml_ng::Value {
    let mut params = serde_yaml_ng::Mapping::new();
    params.insert(
        serde_yaml_ng::Value::from("model"),
        serde_yaml_ng::Value::from(model_id),
    );
    params.insert(
        serde_yaml_ng::Value::from("api_base"),
        serde_yaml_ng::Value::from(api_base),
    );
    if let Some(env) = api_key_env {
        params.insert(
            serde_yaml_ng::Value::from("api_key_env"),
            serde_yaml_ng::Value::from(env),
        );
    }
    let mut model = serde_yaml_ng::Mapping::new();
    model.insert(
        serde_yaml_ng::Value::from("cloud"),
        serde_yaml_ng::Value::Bool(true),
    );
    model.insert(
        serde_yaml_ng::Value::from("cloud_params"),
        serde_yaml_ng::Value::Mapping(params),
    );
    serde_yaml_ng::Value::Mapping(model)
}

/// `cuttle model add --cloud`: write a cloud model entry through the
/// cluster_edit validate → back up → atomic write path (issue #54).
fn cmd_model_add_cloud(
    name: &str,
    model_id: &str,
    api_base: &str,
    api_key_env: Option<&str>,
    tier: Option<&str>,
    explicit: Option<PathBuf>,
) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: cannot read {}: {e}", path.display());
            return 1;
        }
    };
    let mut raw: serde_yaml_ng::Value = match serde_yaml_ng::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: invalid {}: {e}", path.display());
            return 1;
        }
    };
    let Some(root) = raw.as_mapping_mut() else {
        eprintln!("error: {} must be a YAML mapping", path.display());
        return 1;
    };
    if root
        .get(serde_yaml_ng::Value::from("models"))
        .is_none()
    {
        root.insert(
            serde_yaml_ng::Value::from("models"),
            serde_yaml_ng::Value::Mapping(serde_yaml_ng::Mapping::new()),
        );
    }
    let Some(models) = root
        .get_mut(serde_yaml_ng::Value::from("models"))
        .and_then(|m| m.as_mapping_mut())
    else {
        eprintln!("error: models in {} must be a mapping", path.display());
        return 1;
    };
    models.insert(
        serde_yaml_ng::Value::from(name),
        build_cloud_model_entry(model_id, api_base, api_key_env),
    );
    match apply_yaml_value(&path, raw, format!("model {name} added (cloud)")) {
        Ok(change) => {
            print_change(change, Apply::Restart);
            println!("cloud model '{name}' -> {model_id} @ {api_base}");
            if let Some(t) = tier {
                if let Err(e) = set_tier(&path, t, name, true) {
                    eprintln!("warning: could not assign tier '{t}': {e}");
                } else {
                    println!("assigned tier '{t}' -> {name}");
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

/// Re-point detected harness configs to the current gateway (issue #69).
/// User model choices are never touched: the per-harness installers merge
/// only their managed keys/sections, and pi is called with set_default=false
/// so an existing default model survives. Byte-compare before/after decides
/// the honest one-liner.
fn harness_sync(site: &crate::schema::Site, dry_run: bool) -> i32 {
    use crate::harness;
    let mut code = 0;
    let home = crate::proc::home_dir();
    let sentinels: Vec<(&str, std::path::PathBuf)> = vec![
        ("pi", home.join(".pi/agent/cuttle-router.json")),
        (
            "opencode",
            harness::opencode::config_path(),
        ),
        ("claude", home.join(".claude/settings.json")),
        ("codex", home.join(".codex/config.toml")),
    ];
    for (name, path) in &sentinels {
        let present = match *name {
            "pi" => home.join(".pi/agent").exists(),
            "opencode" => harness::opencode::detected(),
            "claude" => harness::claude::detected(),
            _ => harness::codex::detected(),
        };
        if !present {
            println!("{name:<9} not detected, skipped");
            continue;
        }
        let before = std::fs::read(path).ok();
        let res = match *name {
            "pi" => harness::install_pi(site, None, false, dry_run).map(|r| (r.actions, r.backups.iter().map(std::path::PathBuf::from).collect())),
            "opencode" => harness::opencode::install(site, None, dry_run).map(|r| (r.actions, r.backups)),
            "claude" => harness::claude::install(site, None, dry_run).map(|r| (r.actions, r.backups)),
            _ => harness::codex::install(site, None, dry_run).map(|r| (r.actions, r.backups)),
        };
        match res {
            Ok((actions, _backups)) => {
                let after = std::fs::read(path).ok();
                let drifted = if dry_run {
                    actions.iter().any(|a| a.starts_with("wrote") || a.starts_with("replace"))
                } else {
                    before != after
                };
                if drifted {
                    println!("{name:<9} re-synced ({} action(s))", actions.len());
                    for a in actions.iter().filter(|a| !a.starts_with("backup")) {
                        println!("          {a}");
                    }
                } else {
                    println!("{name:<9} in sync");
                }
            }
            Err(e) => {
                eprintln!("{name:<9} error: {e}");
                code = 1;
            }
        }
    }
    code
}

async fn cmd_apply(explicit: Option<PathBuf>, no_daemon: bool) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let daemon = Daemon::new(&cluster, None, "rendered");
    let _ = daemon.stop_children();
    println!("applying {}…", cluster.display());
    let up_code = cmd_up(false, false, no_daemon, true, false, false, Some(cluster.clone())).await;
    // Issue #69: after a stack restart, re-point detected harness configs
    // to the gateway the stack now serves (user model choices untouched).
    if up_code == 0 {
        if let Ok(s) = load_and_validate(&cluster) {
            let _ = harness_sync(&s, false);
        }
    }
    up_code
}

async fn sync_enrolled_nodes_via_controller_or_local(
    cluster: &Path,
    controller_port: u16,
    target_node: Option<&str>,
) -> Option<ProbeSyncResult> {
    if let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
    {
        let url = match target_node {
            Some(n) => format!(
                "http://127.0.0.1:{controller_port}/nodes/probe?node={}",
                urlencoding::encode(n)
            ),
            None => format!("http://127.0.0.1:{controller_port}/nodes/probe"),
        };
        if let Ok(resp) = client.post(&url).send().await {
            if resp.status().is_success() {
                if let Ok(parsed) = resp.json::<ProbeSyncResult>().await {
                    return Some(parsed);
                }
            }
        }
    }
    probe_enrolled_nodes(cluster, target_node).await.ok()
}

/// Issue #19: measured tok/s window for one (model, host, backend) placement
/// from the persisted stats store. Node keys mirror fit.rs's placement
/// candidates (`host/backend` first, then bare `host`). Returns
/// `(tps_mean, samples, last_ts)`; None when the placement has no samples so
/// callers never surface a zero as a measurement.
fn measured_tps_window(
    stats: Option<&PersistedStats>,
    model: &str,
    host: &str,
    backend: Option<&str>,
) -> Option<(f64, usize, f64)> {
    let stats = stats?;
    let candidates: [Option<String>; 2] = [
        backend.map(|b| format!("{host}/{b}")),
        Some(host.to_string()),
    ];
    stats
        .measured
        .iter()
        .filter(|r| r.model == model && !r.samples.is_empty())
        .filter(|r| candidates.iter().flatten().any(|c| *c == r.node))
        .max_by(|a, b| a.last_ts.total_cmp(&b.last_ts))
        .map(|r| (r.tps_mean, r.samples.len(), r.last_ts))
}

/// Issue #19: human label for a measured window, matching the prior-line
/// style used elsewhere (`~N t/s (measured, n=X)`).
fn measured_tps_label(tps_mean: f64, samples: usize) -> String {
    format!("~{tps_mean:.0} t/s (measured, n={samples})")
}

/// Issue #19: merge the measured tok/s window into a model-list placement
/// object. Adds measured_tps_mean / measured_samples / measured_last_ts only
/// when samples exist; unmeasured placements keep the keys absent.
fn merge_measured_tps(
    placement: &mut serde_json::Map<String, Value>,
    stats: Option<&PersistedStats>,
    model: &str,
    host: Option<&str>,
    backend: Option<&str>,
) {
    let Some(host) = host else { return };
    let Some((mean, samples, last_ts)) = measured_tps_window(stats, model, host, backend) else {
        return;
    };
    placement.insert("measured_tps_mean".into(), json!(mean));
    placement.insert("measured_samples".into(), json!(samples));
    placement.insert("measured_last_ts".into(), json!(last_ts));
}

async fn cmd_model_list(json_out: bool, explicit: Option<PathBuf>) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let (_, controller_port, _) = cluster_ports(Some(&cluster));

    // Re-probe enrolled node agents so engines started after join are written
    // into cluster.yaml and immediately visible in `cuttle model list`.
    let probe_sync =
        sync_enrolled_nodes_via_controller_or_local(&cluster, controller_port, None).await;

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
    let mut configured_placements: std::collections::HashSet<(String, String, String)> =
        std::collections::HashSet::new();
    let mut configured_backends: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();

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
                let host = p.get(serde_yaml_ng::Value::from("host")).and_then(|v| v.as_str());
                let backend = p
                    .get(serde_yaml_ng::Value::from("backend"))
                    .and_then(|v| v.as_str());
                let model_id = p
                    .get(serde_yaml_ng::Value::from("model_id"))
                    .and_then(|v| v.as_str());
                if let (Some(h), Some(b)) = (host, backend) {
                    configured_backends.insert((h.to_string(), b.to_string()));
                    if let Some(mid) = model_id {
                        configured_placements.insert((
                            h.to_string(),
                            b.to_string(),
                            mid.to_string(),
                        ));
                    }
                }
                let prior = host.zip(backend).and_then(|(hn, bn)| {
                    prior_map
                        .get(&(name.to_string(), hn.to_string(), bn.to_string()))
                        .copied()
                });
                let (estimated_tps, tps_source, tps_summary) = match prior.map(|pr| &pr.status) {
                    Some(TpsPriorStatus::Measured { tps, samples, .. }) => (
                        Some(*tps),
                        Some(format!("measured, n={samples}")),
                        prior.map(|p| p.summary.clone()),
                    ),
                    Some(TpsPriorStatus::Estimated { tps, .. }) => (
                        Some(*tps),
                        Some("llmfit".to_string()),
                        prior.map(|p| p.summary.clone()),
                    ),
                    Some(TpsPriorStatus::SkippedFallback { reason }) => (
                        None,
                        Some(format!("skipped_fallback: {reason}")),
                        prior.map(|p| p.summary.clone()),
                    ),
                    Some(TpsPriorStatus::Unavailable { reason }) => (
                        None,
                        Some(format!("unavailable: {reason}")),
                        prior.map(|p| p.summary.clone()),
                    ),
                    None => (None, None, None),
                };
                let mut placement_obj = serde_json::Map::new();
                placement_obj.insert("host".into(), json!(host));
                placement_obj.insert("backend".into(), json!(backend));
                placement_obj.insert("model_id".into(), json!(model_id));
                placement_obj.insert(
                    "context".into(),
                    json!(p.get(serde_yaml_ng::Value::from("context")).and_then(|v| v.as_u64())),
                );
                placement_obj.insert("estimated_tps".into(), json!(estimated_tps));
                placement_obj.insert("tps_source".into(), json!(tps_source));
                placement_obj.insert("tps_summary".into(), json!(tps_summary));
                merge_measured_tps(
                    &mut placement_obj,
                    stats.as_ref(),
                    name,
                    host,
                    backend,
                );
                placements.push(Value::Object(placement_obj));
            }
            // Cloud models surface their api_base (never the key) so `model list`
            // can show where the model routes.
            let cloud_api_base = if cloud {
                model
                    .get(serde_yaml_ng::Value::from("cloud_params"))
                    .and_then(|cp| cp.get(serde_yaml_ng::Value::from("api_base")))
                    .and_then(|v| v.as_str())
            } else {
                None
            };
            out.push(serde_json::json!({
                "name": name,
                "cloud": cloud,
                "api_base": cloud_api_base,
                "memory_gb": memory,
                "placements": placements,
            }));
        }
    }

    // Surface live models & newly discovered backends found on enrolled agents.
    let mut empty_discovered_backends: Vec<(String, String, String)> = Vec::new();
    if let Some(ref sync) = probe_sync {
        for db in &sync.discovered_backends {
            if db.models.is_empty() {
                if !configured_backends.contains(&(db.host.clone(), db.backend.clone())) {
                    empty_discovered_backends.push((
                        db.host.clone(),
                        db.backend.clone(),
                        db.control_url.clone(),
                    ));
                    out.push(serde_json::json!({
                        "name": format!("{}/{}", db.host, db.backend),
                        "cloud": false,
                        "memory_gb": Value::Null,
                        "discovered": true,
                        "backend_only": true,
                        "placements": [{
                            "host": db.host,
                            "backend": db.backend,
                            "model_id": Value::Null,
                            "control_url": db.control_url,
                        }],
                    }));
                }
                continue;
            }
            for m in &db.models {
                if configured_placements.contains(&(
                    db.host.clone(),
                    db.backend.clone(),
                    m.id.clone(),
                )) {
                    continue;
                }
                out.push(serde_json::json!({
                    "name": m.id,
                    "cloud": false,
                    "memory_gb": m.size_gb,
                    "discovered": true,
                    "placements": [{
                        "host": db.host,
                        "backend": db.backend,
                        "model_id": m.id,
                        "control_url": db.control_url,
                    }],
                }));
            }
        }
    }

    // Free memory per host: live soft-limit headroom from the controller,
    // so placement decisions can be sanity-checked from the CLI.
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
        if m["backend_only"].as_bool() == Some(true) {
            continue;
        }
        let name = m["name"].as_str().unwrap_or("?");
        let mem = m["memory_gb"]
            .as_f64()
            .map(|v| format!("{v} GB"))
            .unwrap_or_else(|| "-".to_string());
        if m["cloud"].as_bool() == Some(true) {
            let api_base = m["api_base"].as_str().unwrap_or("-");
            println!("{name:<24} cloud {api_base}");
            continue;
        }
        let discovered = m["discovered"].as_bool() == Some(true);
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
                        let mut label = base.clone();
                        if discovered {
                            label = if let Some(url) = p["control_url"].as_str() {
                                format!("{base} ({url}) [discovered]")
                            } else {
                                format!("{base} [discovered]")
                            };
                        }
                        // Issue #19: the measured store wins over priors —
                        // an llmfit estimate must not shadow a measurement.
                        if let (Some(samples), Some(mean)) = (
                            p["measured_samples"].as_u64(),
                            p["measured_tps_mean"].as_f64(),
                        ) {
                            label = format!("{label} [{}]", measured_tps_label(mean, samples as usize));
                        } else if let Some(summary) = p["tps_summary"].as_str() {
                            label = format!("{label} [{summary}]");
                        }
                        Some(label)
                    })
                    .collect()
            })
            .unwrap_or_default();
        println!("{name:<24} {mem:<10} {}", placements.join(", "));
    }
    for (host, backend, url) in empty_discovered_backends {
        let label = format!("{host}/{backend}");
        println!("{label:<24} {:<10} {url} [discovered backend]", "-");
    }
    0
}

/// Join-time version handshake + binary bootstrap lines (issue #56), as pure
/// decision rendering: compares the coordinator's `cuttle_version` from the
/// 200 join payload against `local_version`. The actual bootstrap download
/// runs via `crate::agent::bootstrap_worker_binary` and is exercised
/// integration-only.
fn join_post_payload_lines(
    payload: &Value,
    local_version: &str,
    no_bootstrap: bool,
) -> Vec<String> {
    let coord = payload
        .get("cuttle_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let action =
        crate::agent::bootstrap_decision(local_version, coord, no_bootstrap, false);
    crate::agent::render_bootstrap_action(&action)
}

/// Announce the join-time version handshake and binary bootstrap (issue #56).
/// The join already succeeded and enrollment is saved, so every path here
/// warns on stderr and never fails the join. `version_handshake` prints its
/// own mismatch warning; the bootstrap action lines follow, stderr-only so
/// any machine-readable join output stays clean.
async fn announce_join_handshake(payload: &Value) {
    crate::agent::version_handshake(payload, crate::upgrade::VERSION);
    let coord = payload
        .get("cuttle_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let no_bootstrap = std::env::var("CUTTLE_NO_BOOTSTRAP")
        .ok()
        .is_some_and(|v| v.trim() == "1");
    if no_bootstrap {
        // Same lines `bootstrap_worker_binary` would render for a skip; the
        // opt-out short-circuits before any exe inspection or download.
        for line in join_post_payload_lines(payload, crate::upgrade::VERSION, true) {
            eprintln!("{line}");
        }
        return;
    }
    let exe = std::env::current_exe().unwrap_or_default();
    match crate::agent::bootstrap_worker_binary(&exe, coord).await {
        Ok(action) => {
            for line in crate::agent::render_bootstrap_action(&action) {
                eprintln!("{line}");
            }
        }
        Err(e) => eprintln!(
            "warning: binary bootstrap failed ({e}) — join succeeded; \
             run `cuttle upgrade` to align with the coordinator"
        ),
    }
}

async fn cmd_join(
    raw_code: &str,
    name: Option<String>,
    port: u16,
    coordinator: Option<String>,
    host: &str,
    no_prompt: bool,
    no_service: bool,
) -> i32 {
    let secret = match validate_join_secret(raw_code) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let node_name = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(default_node_name);

    let cfg = DiscoveryConfig {
        allow_prompt: !no_prompt,
        explicit_url: coordinator,
        ..DiscoveryConfig::default()
    };

    let candidates = match resolve_coordinator(&cfg).await {
        Ok(c) if !c.is_empty() => c,
        Ok(_) => {
            eprintln!("error: no coordinator found");
            return 1;
        }
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let agent_token = load_node_enrollment()
        .map(|e| e.agent_token)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(generate_agent_token);

    let dialback_guard = match ensure_dialback_listener(host, port, &agent_token).await {
        Ok(g) => g,
        Err(e) => {
            eprintln!(
                "error: cannot bind local dial-back listener on {host}:{port}: {e} (try `--port <other>`)"
            );
            return 1;
        }
    };

    let mut last_err: Option<String> = None;
    for cand in &candidates {
        match join_with_agent_token(&cand.url, &secret, &node_name, port, Some(&agent_token)).await
        {
            Ok((200, payload, advertise))
                if payload.get("slice").is_some_and(|s| !s.is_null()) =>
            {
                if let Err(e) = save_slice(&payload["slice"]) {
                    eprintln!("error saving slice: {e}");
                    return 1;
                }
                let enrolled_name = payload
                    .get("node")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&node_name)
                    .to_string();
                let enrollment = NodeEnrollment {
                    coordinator_url: cand.url.clone(),
                    node_name: enrolled_name.clone(),
                    agent_token: agent_token.clone(),
                    agent_host: host.to_string(),
                    agent_port: port,
                    advertise_url: Some(advertise),
                    discovery_method: Some(cand.method.as_str().to_string()),
                    joined_at: Some(chrono::Utc::now().to_rfc3339()),
                };
                if let Err(e) = save_node_enrollment(&enrollment) {
                    eprintln!("error saving enrollment state: {e}");
                    return 1;
                }
                println!(
                    "enrolled as {enrolled_name} via {} ({})",
                    cand.method, cand.url
                );
                println!("  state  ~/.cuttle/agent/node.json");
                println!("  slice  ~/.cuttle/agent/slice.json");

                announce_join_handshake(&payload).await;

                // The dial-back listener owns the agent port during pairing;
                // release it before the service starts.
                drop(dialback_guard);

                if no_service {
                    println!("agent service skipped (--no-service).");
                    println!("start it with:  cuttle agent service install");
                    return 0;
                }

                if let Err(e) = install_agent_service(None, None, None) {
                    eprintln!("enrollment saved, but the agent service failed: {e}");
                    eprintln!("run:  cuttle agent service install");
                    return 1;
                }

                let health_url = format!(
                    "http://127.0.0.1:{}/healthz",
                    enrollment.agent_port
                );
                let probe = reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_millis(500))
                    .build()
                    .ok();
                let mut live = false;
                if let Some(client) = probe {
                    for _ in 0..10 {
                        if client
                            .get(&health_url)
                            .send()
                            .await
                            .map(|r| r.status().is_success())
                            .unwrap_or(false)
                        {
                            live = true;
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
                if !live {
                    eprintln!(
                        "enrollment saved, but the agent is not answering on 127.0.0.1:{}",
                        enrollment.agent_port
                    );
                    eprintln!("check:  cuttle agent service status   (logs: ~/.cuttle/logs/)");
                    return 1;
                }

                println!("worker ready — agent service installed and running");
                println!("see the fleet from this machine:  cuttle top");
                return 0;
            }
            Ok((401, payload, _)) if candidates.len() > 1 => {
                // Another coordinator on the network didn't issue this code; try the next candidate.
                let detail = payload
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unauthorized");
                last_err = Some(format!("{} rejected code (401): {detail}", cand.url));
                continue;
            }
            Ok((code, payload, _)) => {
                let detail = payload
                    .get("error")
                    .and_then(|e| e.as_str())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| payload.to_string());
                eprintln!("join failed ({code}) at {}: {detail}", cand.url);
                return 1;
            }
            Err(e) => {
                last_err = Some(format!("{} unreachable: {e}", cand.url));
            }
        }
    }

    eprintln!(
        "join failed: {}",
        last_err.unwrap_or_else(|| "no candidate coordinator accepted the pairing code".into())
    );
    1
}

async fn cmd_node(cmd: NodeCmd) -> i32 {
    if let NodeCmd::Probe {
        name,
        cluster: explicit,
        json: json_out,
    } = cmd
    {
        let Some(c) = explicit.or_else(resolve_cluster_path) else {
            eprintln!("error: no cluster.yaml here and none recorded.");
            return 1;
        };
        let (_, controller_port, _) = cluster_ports(Some(&c));
        let res = match sync_enrolled_nodes_via_controller_or_local(
            &c,
            controller_port,
            name.as_deref(),
        )
        .await
        {
            Some(r) => r,
            None => match probe_enrolled_nodes(&c, name.as_deref()).await {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
        };
        if json_out {
            if let Ok(text) = serde_json::to_string_pretty(&res) {
                println!("{text}");
            }
            return 0;
        }
        if res.probed_nodes.is_empty() {
            println!("no enrolled agent nodes to probe");
            return 0;
        }
        println!("probed: {}", res.probed_nodes.join(", "));
        if res.added_backends.is_empty() {
            println!("new backends: none");
        } else {
            for b in &res.added_backends {
                println!(
                    "  + {}/{} -> {} ({} models)",
                    b.host,
                    b.backend,
                    b.control_url,
                    b.models.len()
                );
            }
        }
        if !res.unreachable_nodes.is_empty() {
            println!("unreachable: {}", res.unreachable_nodes.join(", "));
        }
        return 0;
    }

    let cluster = resolve_cluster_path();
    if cluster.is_none() && !matches!(cmd, NodeCmd::Add { .. }) {
        eprintln!("error: no cluster.yaml here and none recorded.");
        return 1;
    }

    match cmd {
        NodeCmd::Probe { .. } => unreachable!(),
        NodeCmd::Add {
            ttl,
            cluster: explicit_cluster,
            json: json_out,
        } => {
            let target_cluster = explicit_cluster.or(cluster);
            if target_cluster.is_none() {
                eprintln!("error: no cluster to enroll into — run `cuttle up --init` first.");
                return 1;
            }
            let (_, controller_port, _) = cluster_ports(target_cluster.as_deref());
            match issue_join_code(ttl) {
                Ok(cred) => {
                    let base = advertise_base();
                    let coordinator_url = format!("{base}:{controller_port}");
                    if json_out {
                        let out = json!({
                            "code": cred.code,
                            "token": cred.token,
                            "coordinator_url": coordinator_url,
                            "port": controller_port,
                            "expires_in": cred.ttl_seconds,
                        });
                        if let Ok(s) = serde_json::to_string_pretty(&out) {
                            println!("{s}");
                        }
                        return 0;
                    }
                    let mins = (cred.ttl_seconds.max(1) + 59) / 60;
                    println!("enroll the new machine with one command:");
                    println!();
                    println!("  cuttle join {}", cred.code);
                    println!();
                    println!("no cuttle on that machine yet? one line:");
                    println!(
                        "  curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh -s -- --code {}",
                        cred.code
                    );
                    println!();
                    println!(
                        "pairing code: {}  (single-use, expires in {} {})",
                        cred.code,
                        mins,
                        if mins == 1 { "minute" } else { "minutes" }
                    );
                    println!("the agent service installs automatically; then `cuttle top` shows the fleet.");
                    println!("if discovery cannot reach this host, pass the coordinator URL:");
                    println!(
                        "  cuttle join {} --coordinator {coordinator_url}",
                        cred.code
                    );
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

/// `cuttle key rotate` — new master key into ~/.cuttle/master.key (0600).
/// Never echoes the key material; the gateway and harnesses read it from the
/// file (or CUTTLE_MASTER_KEY / legacy cluster.yaml via `resolve_master_key`).
fn cmd_key_rotate() -> i32 {
    let path = crate::schema::master_key_file_path();
    let key = crate::schema::generate_master_key();
    if let Err(e) = crate::schema::write_master_key_file(&path, &key) {
        eprintln!("error writing {}: {e}", path.display());
        return 1;
    }
    println!("wrote new gateway master key to {} (mode 0600)", path.display());
    println!("next: run `cuttle apply`, then re-run `cuttle harness install` so every harness picks up the new key");
    0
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

fn site_or_default(explicit: Option<PathBuf>) -> Result<PathBuf, String> {    explicit.or_else(resolve_cluster_path).ok_or_else(|| {
        format!(
            "no cluster.yaml found — run `cuttle up --init` (it creates {})",
            default_cluster_path().display()
        )
    })
}

async fn cmd_netcheck(
    target: Option<String>,
    port: Option<u16>,
    cluster: Option<PathBuf>,
    timeout_ms: u64,
    json_out: bool,
) -> i32 {
    let timeout = Duration::from_millis(timeout_ms.max(100));
    let targets = if let Some(raw) = target {
        match netcheck::parse_target(&raw, port, None) {
            Ok(t) => vec![t],
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        }
    } else if let Some(cluster_path) = cluster {
        let site = match load_site(&cluster_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        };
        netcheck::targets_from_site(&site)
    } else {
        let site = resolve_cluster_path().and_then(|p| load_site(&p).ok());
        netcheck::discover_default_targets(site.as_ref())
    };

    let report = netcheck::run_netcheck(&targets, timeout).await;
    if json_out {
        if let Ok(text) = serde_json::to_string_pretty(&report) {
            println!("{text}");
        }
    } else {
        netcheck::print_report(&report);
    }
    if report.ok { 0 } else { 1 }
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
        // Render once, after the cluster write, so apply can see whether
        // litellm.yaml actually changed.
        render: false,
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
    println!("{}", placement.change.summary);
    println!("wrote {}", placement.change.path.display());
    match &placement.change.backup {
        Some(backup) => println!("backup {}", backup.display()),
        None => println!("backup none — this file did not exist yet"),
    }
    if placement.controller_reloaded {
        println!("reloaded controller");
    }
    if placement.router_reloaded {
        println!("reloaded router");
    }
    let report = match apply_rendered_cluster(&cluster_path).await {
        Ok(report) => report,
        Err(e) => {
            eprintln!("error applying cluster: {e}");
            println!("note: run `cuttle apply` so litellm picks up the new model route");
            return 1;
        }
    };
    if report.controller_reloaded && !placement.controller_reloaded {
        println!("reloaded controller");
    }
    if report.router_reloaded && !placement.router_reloaded {
        println!("reloaded router");
    }
    if report.litellm_restarted {
        println!("restarted litellm");
    } else if report.litellm_restart_failed {
        eprintln!(
            "error: litellm was stopped and failed to restart — proxy may be down; run `cuttle apply`"
        );
    } else if report.litellm_changed && crate::proc::owned("cuttle-litellm") {
        println!("note: run `cuttle apply` so litellm picks up the new model route");
    } else if report.litellm_changed {
        println!("take effect with: cuttle apply");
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


/// One entry of a `cuttle eval` prompts file (issue #20).
#[derive(serde::Deserialize)]
struct EvalExpect {
    tier: Option<String>,
    model: Option<String>,
}

#[derive(serde::Deserialize)]
struct EvalEntry {
    prompt: String,
    expect: EvalExpect,
}

#[derive(serde::Deserialize)]
struct EvalFile {
    prompts: Vec<EvalEntry>,
}

/// Parse a prompts file as either a `prompts:` mapping or a bare list.
fn parse_eval_file(text: &str) -> Result<Vec<EvalEntry>, String> {
    if let Ok(file) = serde_yaml_ng::from_str::<EvalFile>(text) {
        return Ok(file.prompts);
    }
    serde_yaml_ng::from_str::<Vec<EvalEntry>>(text)
        .map_err(|e| e.to_string())
}

/// One replayed prompt: the expectation, what the router actually decided,
/// and whether the row passes.
struct EvalRow {
    prompt: String,
    expect_tier: Option<String>,
    expect_model: Option<String>,
    actual_tier: Option<String>,
    actual_model: Option<String>,
    pass: bool,
}

/// Diff one router `route()` result against its expectation. Tier mismatch
/// always fails; model mismatch fails only when `expect.model` is given.
fn eval_check(entry: &EvalEntry, result: &Value) -> EvalRow {
    let actual_tier = result
        .get("tier")
        .and_then(Value::as_str)
        .map(str::to_string);
    let actual_model = result
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let tier_ok = entry
        .expect
        .tier
        .as_ref()
        .is_none_or(|t| actual_tier.as_deref() == Some(t.as_str()));
    let model_ok = entry
        .expect
        .model
        .as_ref()
        .is_none_or(|m| actual_model.as_deref() == Some(m.as_str()));
    EvalRow {
        prompt: entry.prompt.clone(),
        expect_tier: entry.expect.tier.clone(),
        expect_model: entry.expect.model.clone(),
        actual_tier,
        actual_model,
        pass: tier_ok && model_ok,
    }
}

/// Exit code for `cuttle eval`: non-zero when any row regressed.
fn eval_exit_code(rows: &[EvalRow]) -> i32 {
    if rows.iter().any(|r| !r.pass) {
        1
    } else {
        0
    }
}

fn eval_render_table(rows: &[EvalRow]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<60} | {:<19} | {:<20} | RESULT\n",
        "PROMPT", "TIER (exp\u{2192}act)", "MODEL"
    ));
    for row in rows {
        let prompt: String = row.prompt.chars().take(60).collect();
        let tier = match (&row.expect_tier, &row.actual_tier) {
            (Some(e), Some(a)) => format!("{e}\u{2192}{a}"),
            (Some(e), None) => format!("{e}\u{2192}?"),
            (None, Some(a)) => format!("?\u{2192}{a}"),
            (None, None) => "?\u{2192}?".to_string(),
        };
        let model = row.actual_model.as_deref().unwrap_or("?");
        out.push_str(&format!(
            "{prompt:<60} | {tier:<19} | {model:<20} | {}\n",
            if row.pass { "PASS" } else { "FAIL" }
        ));
    }
    let failed = rows.iter().filter(|r| !r.pass).count();
    out.push_str(&format!("\n{} passed, {} failed\n", rows.len() - failed, failed));
    out
}

fn eval_render_json(rows: &[EvalRow]) -> String {
    let results: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "prompt": row.prompt,
                "expect": {"tier": row.expect_tier, "model": row.expect_model},
                "actual": {"tier": row.actual_tier, "model": row.actual_model},
                "pass": row.pass,
            })
        })
        .collect();
    let failed = rows.iter().filter(|r| !r.pass).count();
    serde_json::to_string_pretty(&json!({
        "results": results,
        "passed": rows.len() - failed,
        "failed": failed,
    }))
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::telemetry::MeasuredRecord;

    #[test]
    fn model_load_summary_is_human_not_raw_json() {
        let payload = json!({
            "model": "qwen3:14b", "backend": "omlx", "host": "studio", "status": "loaded"
        });
        let out = render_model_op_human(Op::Ensure, 200, &payload, None, None);
        assert!(out.contains("qwen3:14b"));
        assert!(out.contains("studio"));
        assert!(out.contains("loaded"));
        assert!(!out.contains("{\""), "human summary leaked raw JSON: {out}");
    }

    #[test]
    fn model_op_json_output_is_the_raw_controller_payload() {
        let body = r#"{"model":"qwen3:14b","backend":"omlx","host":"studio","status":"loaded","pid":421}"#;
        let out = raw_controller_body(body).expect("json passthrough");
        let expected = serde_json::to_string_pretty(&json!({
            "model": "qwen3:14b", "backend": "omlx", "host": "studio",
            "status": "loaded", "pid": 421
        }))
        .unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn ensure_202_message_names_loading_and_wait_budget() {
        let payload = json!({
            "model": "qwen3:14b", "backend": "omlx", "host": "studio", "status": "loading"
        });
        let out = render_model_op_human(Op::Ensure, 202, &payload, Some(30_000), None);
        assert!(out.contains("loading"));
        assert!(out.contains("30000"));
        assert!(out.contains("cuttle status"));
        assert!(!out.contains("{\""));
        // Retry-After from the controller wins over the CLI wait budget.
        let out2 = render_model_op_human(Op::Ensure, 202, &payload, Some(30_000), Some(5_000));
        assert!(out2.contains("5000"));
        assert!(out2.contains("loading"));
    }

    #[test]
    fn key_rotate_parses_without_extra_flags() {
        match Cli::parse_from(["cuttle", "key", "rotate"]).command {
            Some(Commands::Key { cmd: KeyCmd::Rotate }) => {}
            _ => panic!("expected Commands::Key::Rotate"),
        }
    }

    #[test]
    fn up_parses_no_engines_flag() {
        match Cli::parse_from(["cuttle", "up", "--no-engines"]).command {
            Some(Commands::Up { no_engines, .. }) => assert!(no_engines),
            _ => panic!("expected Commands::Up"),
        }
        match Cli::parse_from(["cuttle", "up"]).command {
            Some(Commands::Up { no_engines, .. }) => assert!(!no_engines),
            _ => panic!("expected Commands::Up"),
        }
    }

    #[test]
    fn engine_autostart_parses_target_remove_and_cluster() {
        match Cli::parse_from([
            "cuttle",
            "engine",
            "autostart",
            "studio/omlx",
            "--remove",
            "--cluster",
            "/tmp/c.yaml",
        ])
        .command
        {
            Some(Commands::Engine {
                cmd:
                    EngineCmd::Autostart {
                        target,
                        remove,
                        cluster,
                    },
            }) => {
                assert_eq!(target, "studio/omlx");
                assert!(remove);
                assert_eq!(cluster, Some(PathBuf::from("/tmp/c.yaml")));
            }
            _ => panic!("expected EngineCmd::Autostart"),
        }
        match Cli::parse_from(["cuttle", "engine", "autostart", "omlx"]).command {
            Some(Commands::Engine {
                cmd:
                    EngineCmd::Autostart {
                        target,
                        remove,
                        cluster,
                    },
            }) => {
                assert_eq!(target, "omlx");
                assert!(!remove);
                assert_eq!(cluster, None);
            }
            _ => panic!("expected EngineCmd::Autostart"),
        }
    }

    // Issue #19: measured tok/s store surfaced by `cuttle model list`.

    fn fabricated_stats() -> PersistedStats {
        PersistedStats {
            version: 1,
            models: std::collections::HashMap::new(),
            measured: vec![
                MeasuredRecord {
                    model: "qwen3:14b".to_string(),
                    node: "studio/omlx".to_string(),
                    samples: [42.0, 48.0].into(),
                    tps_mean: 45.0,
                    tps_p50: 45.0,
                    last_ts: 1_734_100_000.0,
                },
                MeasuredRecord {
                    model: "ghost:7b".to_string(),
                    node: "mini/omlx".to_string(),
                    samples: std::collections::VecDeque::new(),
                    tps_mean: 0.0,
                    tps_p50: 0.0,
                    last_ts: 0.0,
                },
            ],
        }
    }

    #[test]
    fn model_list_json_reports_measured_window_for_served_model() {
        let stats = fabricated_stats();
        let mut placement = serde_json::Map::new();
        placement.insert("host".into(), json!("studio"));
        placement.insert("backend".into(), json!("omlx"));
        merge_measured_tps(
            &mut placement,
            Some(&stats),
            "qwen3:14b",
            Some("studio"),
            Some("omlx"),
        );
        assert_eq!(placement["measured_tps_mean"], json!(45.0));
        assert_eq!(placement["measured_samples"], json!(2));
        assert_eq!(placement["measured_last_ts"], json!(1_734_100_000.0));
    }

    #[test]
    fn model_list_json_omits_measured_when_no_samples() {
        let stats = fabricated_stats();
        // Model never served: no measured keys at all.
        let mut unmeasured = serde_json::Map::new();
        merge_measured_tps(
            &mut unmeasured,
            Some(&stats),
            "unmeasured:7b",
            Some("studio"),
            Some("omlx"),
        );
        assert!(unmeasured.get("measured_tps_mean").is_none());
        assert!(unmeasured.get("measured_samples").is_none());
        // Record exists but its sample window is empty: never a zero.
        let mut rolled_off = serde_json::Map::new();
        merge_measured_tps(
            &mut rolled_off,
            Some(&stats),
            "ghost:7b",
            Some("mini"),
            Some("omlx"),
        );
        assert!(rolled_off.get("measured_samples").is_none());
        // No stats file at all: still absent, not zero.
        let mut no_stats = serde_json::Map::new();
        merge_measured_tps(
            &mut no_stats,
            None,
            "qwen3:14b",
            Some("studio"),
            Some("omlx"),
        );
        assert!(no_stats.get("measured_tps_mean").is_none());
    }

    #[test]
    fn measured_label_matches_prior_line_style() {
        let label = measured_tps_label(45.0, 7);
        assert!(label.starts_with('~'));
        assert!(label.contains("(measured"));
        assert!(label.contains("n=7"));
    }

    // Issue #20: `cuttle eval` routing-regression replay.

    fn eval_entry(prompt: &str, tier: Option<&str>, model: Option<&str>) -> EvalEntry {
        EvalEntry {
            prompt: prompt.to_string(),
            expect: EvalExpect {
                tier: tier.map(str::to_string),
                model: model.map(str::to_string),
            },
        }
    }

    fn route_result(tier: &str, model: &str) -> Value {
        json!({ "tier": tier, "model": model })
    }

    #[test]
    fn eval_check_produces_one_pass_and_one_fail_row() {
        let entries = [
            eval_entry("fix a failing rust test", Some("trivial"), None),
            eval_entry("design a distributed scheduler", Some("trivial"), None),
        ];
        let rows: Vec<EvalRow> = vec![
            eval_check(&entries[0], &route_result("trivial", "bonsai")),
            eval_check(&entries[1], &route_result("heavy", "qwen3:14b")),
        ];
        assert!(rows[0].pass);
        assert!(!rows[1].pass);
        // Mixed rows must drive a non-zero exit.
        assert_eq!(eval_exit_code(&rows), 1);
        assert_eq!(eval_exit_code(&rows[..1]), 0);
    }

    #[test]
    fn eval_model_expectation_only_fails_when_given() {
        // No expect.model: a model choice never fails the row.
        let row = eval_check(
            &eval_entry("hello", Some("trivial"), None),
            &route_result("trivial", "bonsai"),
        );
        assert!(row.pass);
        // expect.model given and differing: fail.
        let row = eval_check(
            &eval_entry("hello", Some("trivial"), Some("qwen3:4b")),
            &route_result("trivial", "bonsai"),
        );
        assert!(!row.pass);
        // expect.model given and matching: pass.
        let row = eval_check(
            &eval_entry("hello", Some("trivial"), Some("bonsai")),
            &route_result("trivial", "bonsai"),
        );
        assert!(row.pass);
    }

    #[test]
    fn eval_table_truncates_prompt_and_marks_pass_fail() {
        let entries = [
            eval_entry("x".repeat(80).as_str(), Some("trivial"), None),
            eval_entry("short", Some("heavy"), None),
        ];
        let rows = [
            eval_check(&entries[0], &route_result("trivial", "bonsai")),
            eval_check(&entries[1], &route_result("trivial", "qwen3:14b")),
        ];
        let table = eval_render_table(&rows);
        assert!(table.contains("PASS"));
        assert!(table.contains("FAIL"));
        assert!(table.contains("trivial\u{2192}trivial"));
        assert!(table.contains("heavy\u{2192}trivial"));
        // Prompt cell capped at 60 chars: 80 x's truncated, short row intact.
        assert!(!table.contains(&"x".repeat(61)));
        assert!(table.contains(&"x".repeat(60)));
        assert!(table.contains("short"));
    }

    #[test]
    fn eval_json_shape_is_stable() {
        let entries = [eval_entry("hello", Some("trivial"), Some("bonsai"))];
        let rows = [eval_check(
            &entries[0],
            &route_result("trivial", "bonsai"),
        )];
        let out: Value = serde_json::from_str(&eval_render_json(&rows)).expect("valid json");
        assert_eq!(out["passed"], json!(1));
        assert_eq!(out["failed"], json!(0));
        let row = &out["results"][0];
        assert_eq!(row["prompt"], json!("hello"));
        assert_eq!(row["expect"]["tier"], json!("trivial"));
        assert_eq!(row["expect"]["model"], json!("bonsai"));
        assert_eq!(row["actual"]["tier"], json!("trivial"));
        assert_eq!(row["actual"]["model"], json!("bonsai"));
        assert_eq!(row["pass"], json!(true));
    }

    #[test]
    fn eval_file_accepts_prompts_key_and_bare_list() {
        let mapped = "prompts:\n  - prompt: hello\n    expect: {tier: trivial}\n";
        let entries = parse_eval_file(mapped).expect("mapped form");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].prompt, "hello");
        assert_eq!(entries[0].expect.tier.as_deref(), Some("trivial"));
        let bare = "- prompt: hello\n  expect: {tier: trivial}\n";
        let entries = parse_eval_file(bare).expect("bare list form");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].prompt, "hello");
        assert!(parse_eval_file("prompts: []").unwrap().is_empty());
    }

    #[test]
    fn build_cloud_model_entry_marks_cloud_and_stores_params_without_key_material() {
        let entry = build_cloud_model_entry(
            "glm-4.6",
            "https://opencode.ai/zen/v1",
            Some("OPENCODE_API_KEY"),
        );
        assert_eq!(
            entry.get(serde_yaml_ng::Value::from("cloud")),
            Some(&serde_yaml_ng::Value::Bool(true))
        );
        let cp = entry
            .get(serde_yaml_ng::Value::from("cloud_params"))
            .expect("cloud_params");
        assert_eq!(
            cp.get(serde_yaml_ng::Value::from("model")).and_then(|v| v.as_str()),
            Some("glm-4.6")
        );
        assert_eq!(
            cp.get(serde_yaml_ng::Value::from("api_base"))
                .and_then(|v| v.as_str()),
            Some("https://opencode.ai/zen/v1")
        );
        assert_eq!(
            cp.get(serde_yaml_ng::Value::from("api_key_env"))
                .and_then(|v| v.as_str()),
            Some("OPENCODE_API_KEY")
        );
        // No key env supplied: the field is absent (render then defaults it),
        // and only the env var name is stored — never key material.
        let entry2 = build_cloud_model_entry("glm-4.6", "https://x/v1", None);
        assert!(entry2
            .get(serde_yaml_ng::Value::from("cloud_params"))
            .and_then(|cp| cp.get(serde_yaml_ng::Value::from("api_key_env")))
            .is_none());
        let yaml = serde_yaml_ng::to_string(&entry).unwrap();
        assert!(!yaml.contains("sk-"), "key material leaked: {yaml}");
    }

    #[test]
    fn model_add_cloud_writes_valid_placement_free_cluster_yaml() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("cluster.yaml");
        std::fs::write(
            &path,
            "version: 2\nhosts: {}\nrouting:\n  tiers: {}\nmodels: {}\n",
        )
        .unwrap();
        let code = cmd_model_add_cloud(
            "glm-4.6",
            "glm-4.6",
            "https://opencode.ai/zen/v1",
            Some("OPENCODE_API_KEY"),
            Some("normal"),
            Some(path.clone()),
        );
        assert_eq!(code, 0);
        // The result must survive load_and_validate with the model cloud-flagged
        // and placement-free.
        load_and_validate(&path).expect("cloud entry must validate");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("cloud: true"), "missing cloud flag: {text}");
        assert!(
            !text.contains("placements"),
            "cloud model must not carry placements: {text}"
        );
        assert!(
            text.contains("api_key_env: OPENCODE_API_KEY"),
            "missing api_key_env: {text}"
        );
        // Tier assignment landed on the same entry.
        assert!(text.contains("glm-4.6"), "missing model name: {text}");
    }

    #[test]
    fn model_add_cloud_flags_and_clap_conflict_rules() {
        // --cloud with a local placement flag is one clear clap error.
        assert!(Cli::try_parse_from([
            "cuttle",
            "model",
            "add",
            "x",
            "--cloud",
            "--api-base",
            "http://a/v1",
            "--host",
            "studio"
        ])
        .is_err());
        // --api-base requires --cloud; --cloud requires --api-base.
        assert!(Cli::try_parse_from([
            "cuttle",
            "model",
            "add",
            "x",
            "--api-base",
            "http://a/v1"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "cuttle",
            "model",
            "add",
            "x",
            "--cloud"
        ])
        .is_err());
        // A valid cloud add parses with all three fields.
        match Cli::try_parse_from([
            "cuttle",
            "model",
            "add",
            "x",
            "--cloud",
            "--api-base",
            "http://a/v1",
            "--api-key-env",
            "K",
        ])
        .unwrap()
        .command
        {
            Some(Commands::Model {
                cmd:
                    ModelCmd::Add {
                        cloud,
                        api_base,
                        api_key_env,
                        ..
                    },
            }) => {
                assert!(cloud);
                assert_eq!(api_base.as_deref(), Some("http://a/v1"));
                assert_eq!(api_key_env.as_deref(), Some("K"));
            }
            _ => panic!("expected Commands::Model::Add with cloud fields"),
        }
    }
#[test]
fn join_post_payload_match_is_silent() {
    let payload = json!({ "slice": {}, "cuttle_version": "0.8.22" });
    assert!(join_post_payload_lines(&payload, "0.8.22", false).is_empty());
}

#[test]
fn join_post_payload_no_coordinator_version_is_silent() {
    let payload = json!({ "slice": {} });
    assert!(join_post_payload_lines(&payload, "0.8.22", false).is_empty());
}

#[test]
fn join_post_payload_mismatch_names_both_versions() {
    let payload = json!({ "slice": {}, "cuttle_version": "0.9.0" });
    let lines = join_post_payload_lines(&payload, "0.8.22", false);
    let joined = lines.join("\n");
    assert!(joined.contains("0.8.22"), "local version missing: {joined}");
    assert!(joined.contains("0.9.0"), "coordinator version missing: {joined}");
}

#[test]
fn join_post_payload_worker_newer_warns_mismatch() {
    let payload = json!({ "slice": {}, "cuttle_version": "0.8.22" });
    let lines = join_post_payload_lines(&payload, "0.9.0", false);
    assert!(lines.iter().any(|l| l.contains("warning: version mismatch")));
    assert!(lines.iter().any(|l| l.contains("0.8.22") && l.contains("0.9.0")));
}

#[test]
fn join_post_payload_no_bootstrap_emits_skip_line() {
    let payload = json!({ "slice": {}, "cuttle_version": "0.9.0" });
    let lines = join_post_payload_lines(&payload, "0.8.22", true);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("bin bootstrap skipped:"));
    assert!(lines[0].contains("CUTTLE_NO_BOOTSTRAP=1"));
}
}

