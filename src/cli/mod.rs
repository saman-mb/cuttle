//! Cuttle CLI: `Cli`/`Commands` parsing, top-level dispatch, and the command
//! families split into submodules (issue #63). Shared helpers (`Apply`,
//! `print_change`, `site_or_default`) stay here because dispatch and several
//! families use them.

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crate::agent::{
    agent_service_status, install_agent_service, join_with_agent_token, resolve_agent_run_config,
    run_agent, save_node_enrollment, save_slice, uninstall_agent_service, NodeEnrollment,
    DEFAULT_AGENT_HOST,
};
use crate::cluster_edit::Change;
use crate::controller::{build_config, run_server, Controller};
use crate::daemon::{
    default_cluster_path, install_service, resolve_cluster_path, service_loaded, stop_service,
    uninstall_service, Daemon,
};
use crate::discovery::{normalize_coordinator_url, DiscoveryMethod, DEFAULT_CONTROLLER_PORT};
use crate::doctor::{print_report, run_doctor};
use crate::devices;
use crate::engines::{install_llama_cpp, supervised_command};
use crate::fit::{day1_tps_priors, ModelTpsPrior, DEFAULT_MIN_MEASURED_SAMPLES};
use crate::harness::{install_pi, uninstall_pi};
use crate::netcheck;
use crate::probe::{probe, probe_bandwidth_profile};
use crate::render::render_all;
use crate::router::telemetry::load_persisted_stats;
use crate::router::{routing_config, run_router, RouterService};
use crate::schema::{load_and_validate, load_site, validate_site};
use crate::skills::{default_dests, install_skills, skill_names, write_prompt, INSTALL_PROMPT};
use crate::tui::{print_plain, run_top_with_options};

mod harness;
mod misc;
mod model;
mod node;
mod setup;
mod up;

use harness::harness_sync;
use misc::{
    cmd_dashboard, cmd_gateway, cmd_key_rotate, cmd_local, cmd_local_status, cmd_netcheck,
    cmd_status, eval_check, eval_exit_code, eval_render_json, eval_render_table,
    parse_eval_file,
};
use model::{
    cmd_model_add, cmd_model_add_cloud, cmd_model_get, cmd_model_list, cmd_model_op,
    cmd_model_remove, cmd_model_search, cmd_tier, Op,
};
use node::{announce_join_handshake, cmd_host_add, cmd_join, cmd_node};
use up::{cmd_apply, cmd_reload, cmd_sweep, cmd_upgrade, cmd_up};

pub use misc::{gateway_urls, open_in_browser};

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
    /// Start with this machine and gradually add more computers
    Setup(setup::SetupArgs),
    /// Inspect or switch local worker profiles.
    Mode {
        #[arg(value_parser = ["list","status","set"])]
        action: String,
        #[arg(value_parser = ["speed","intelligence"])]
        name: Option<String>,
        #[arg(long)]
        cluster: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Measure concurrent local requests up to advertised capacity.
    Bench {
        #[arg(long)]
        cluster: Option<PathBuf>,
        #[arg(long, conflicts_with="mode")]
        model: Option<String>,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long, default_value_t=8)]
        workers: usize,
    },
    /// Test a real automatic completion through the cluster gateway
    Verify {
        #[arg(long)]
        cluster: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Verify the gateway and connect coding clients
    Connect {
        #[arg(value_enum)]
        target: Option<HarnessTarget>,
        #[arg(long)]
        cluster: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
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
    /// Remember a machine before it is powered on or connected
    Plan {
        name: String,
        /// Description, for example "Linux PC, 24 GB GPU"
        #[arg(long)]
        hardware: Option<String>,
        /// Optional Wake-on-LAN MAC address
        #[arg(long)]
        mac: Option<String>,
        /// Approve an Ollama chat model to pull once this worker joins
        #[arg(long)]
        ollama: Option<String>,
        /// Coordinator configuration for a queued pull
        #[arg(long, requires = "ollama")]
        cluster: Option<PathBuf>,
    },
    /// Forget the saved plan for a machine, leaving any active enrolment intact
    Forget { name: String },
    /// Send a Wake-on-LAN packet to a previously configured machine
    Wake { name: String },
    /// Issue a short pairing code and single-use join token
    Add {
        /// Include this machine name in the worker instructions
        #[arg(long)]
        name: Option<String>,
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
    /// Install a cuttle worker on a remote host over SSH: issue a pairing code,
    /// then run the coordinator's /bootstrap.sh one-liner on the target
    /// (BatchMode, never interactive remotely)
    Install {
        /// SSH target, resolved as-is (user@host or ssh-config alias)
        host: String,
        /// Coordinator URL (defaults to this cluster's controller advertise URL)
        #[arg(long)]
        coordinator: Option<String>,
        /// Pairing code lifetime in seconds
        #[arg(long, default_value_t = 600)]
        ttl: i64,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// List nodes (hosts) in the cluster
    Ls,
    /// Remove a node from cluster.yaml
    Remove { name: String },
    /// Uninstall a cuttle worker from a remote host over SSH: stop the agent
    /// service, remove the binary and ~/.cuttle/agent state, and un-enroll the
    /// host from cluster.yaml (never touches ~/.cuttle/models)
    Purge {
        /// SSH target, resolved as-is (user@host or ssh-config alias)
        host: String,
        /// Keep ~/.cuttle/agent (enrollment state) on the remote host
        #[arg(long)]
        keep_config: bool,
    },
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
pub fn run() -> ExitCode {
    let cli = Cli::parse();
    let Some(cmd) = cli.command else {
        let mut c = Cli::command();
        let _ = c.print_help();
        println!(
            "\nquick start:   cuttle setup   (start with this machine)  ·  cuttle status   (see the running stack)"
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
        Commands::Mode {action,name,cluster,dry_run} => {
            if action=="list" {println!("speed\nintelligence");return 0}
            let path=match site_or_default(cluster){Ok(p)=>p,Err(e)=>{eprintln!("{e}");return 1}};
            let result=match (action.as_str(),name) {
                ("status",None)=>crate::modes::current(&path),
                ("set",Some(n))=>crate::modes::switch(&path,&n,dry_run).await,
                _=>{eprintln!("use mode status or mode set <name>");return 1}
            };
            match result {Ok(msg)=>{println!("{msg}");0},Err(e)=>{eprintln!("{e}");1}}
        }
        Commands::Bench {cluster,model,mode,workers} => {
            let path=match site_or_default(cluster){Ok(p)=>p,Err(e)=>{eprintln!("{e}");return 1}};
            match crate::modes::bench(&path,model,mode,workers).await {
                Ok(())=>0, Err(e)=>{eprintln!("{e}");1}
            }
        }
        Commands::Setup(args) => setup::run(args).await,
        Commands::Verify { cluster, json } => setup::verify(cluster, json).await,
        Commands::Connect { target, cluster, dry_run } => {
            if !dry_run && setup::verify(cluster.clone(), false).await != 0 {
                return 1;
            }
            Box::pin(dispatch(Commands::Harness { cmd: HarnessCmd::Install {
                target, site: cluster, pi_agent_dir: None, claude_settings: None,
                codex_config: None, no_set_default: false, dry_run,
            }})).await
        }
        Commands::Probe { docker } => {
            let info = probe().await;
            let bw = probe_bandwidth_profile(&info);
            let site_val = crate::probe::local_starter(&info, docker);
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
/// How a change reaches a running stack.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Apply {
    /// Re-render and restart children (`cuttle apply`).
    Restart,
    /// Reload the router and controller only (`cuttle reload`).
    Reload,
}

pub(crate) fn print_change(change: Change, apply: Apply) {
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
pub(crate) fn site_or_default(explicit: Option<PathBuf>) -> Result<PathBuf, String> {    explicit.or_else(resolve_cluster_path).ok_or_else(|| {
        format!(
            "no cluster.yaml found — run `cuttle up --init` (it creates {})",
            default_cluster_path().display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
