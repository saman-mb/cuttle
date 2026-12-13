//! Stack lifecycle commands: `cuttle up`/`apply`/`reload`/`sweep`/`upgrade`.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::daemon::{
    cluster_ports, default_children, default_cluster_path, ensure_litellm_installed,
    ensure_master_key, install_service, record_cluster_path, resolve_cluster_path,
    service_is_current, service_loaded, Daemon,
};
use crate::doctor::{print_report, run_doctor};
use crate::probe::{probe, starter_site};
use crate::render::render_all;
use crate::schema::load_and_validate;

use super::harness::harness_sync;

pub(crate) async fn cmd_upgrade(version: Option<String>, check: bool, rollback: bool) -> i32 {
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
pub(crate) async fn cmd_up(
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
pub(crate) async fn cmd_sweep(idle_minutes: Option<f64>, explicit: Option<PathBuf>) -> i32 {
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
pub(crate) async fn cmd_reload(explicit: Option<PathBuf>) -> i32 {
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
pub(crate) async fn cmd_apply(explicit: Option<PathBuf>, no_daemon: bool) -> i32 {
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
/// Cloud-only starter used by `cuttle up --init --cloud`.
const CLOUD_ONLY: &str = include_str!("../../examples/cloud-only/cluster.yaml");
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
