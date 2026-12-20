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
use crate::probe::{local_starter, probe};
use crate::schema::load_and_validate;

use super::harness::harness_sync;

fn worker_unit_matches(unit: &str, exe: &Path) -> bool {
    let systemd = format!("ExecStart={} agent run", exe.display());
    let launchd = format!("<string>{}</string>", exe.display());
    unit.lines().any(|line| line.trim() == systemd)
        || (unit.lines().any(|line| line.trim() == launchd)
            && unit.contains("<string>agent</string>") && unit.contains("<string>run</string>"))
}

fn running_worker(exe: &Path) -> Option<crate::agent::NodeEnrollment> {
    let enrollment = crate::agent::load_node_enrollment()?;
    let unit = std::fs::read_to_string(crate::agent::agent_service_paths().0).ok()?;
    (worker_unit_matches(&unit, exe) && crate::agent::agent_service_loaded()).then_some(enrollment)
}

async fn restart_worker(node: &crate::agent::NodeEnrollment) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    let status = tokio::process::Command::new("launchctl")
        .args(["kickstart", "-k", &format!("gui/{}/{}", nix::unistd::getuid(), crate::agent::AGENT_SERVICE_ID)])
        .status().await?;
    #[cfg(not(target_os = "macos"))]
    let status = tokio::process::Command::new("systemctl")
        .args(["--user", "restart", crate::agent::AGENT_SYSTEMD_UNIT])
        .status().await?;
    anyhow::ensure!(status.success(), "worker service restart failed ({status})");
    let host = match node.agent_host.as_str() {
        "0.0.0.0" | "" => "127.0.0.1",
        "::" => "[::1]",
        other => other,
    };
    let url = format!("http://{host}:{}/healthz", node.agent_port);
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_millis(400)).build()?;
    for _ in 0..20 {
        if let Ok(response) = client.get(&url).send().await {
            if response.status().is_success() {
                if let Ok(body) = response.json::<Value>().await {
                    if body["role"] == "agent" && body["status"] == "ok" {
                        return Ok(());
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    anyhow::bail!("worker did not become healthy at {url}")
}

async fn activate_worker<F, Fut, R>(mut restart: F, restore: R) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
    R: FnOnce() -> anyhow::Result<()>,
{
    if let Err(error) = restart().await {
        restore().map_err(|e| anyhow::anyhow!("{error}. Rollback failed: {e}"))?;
        restart().await.map_err(|e| anyhow::anyhow!("{error}. Previous binary restored but restart failed: {e}"))?;
        anyhow::bail!("{error}. Previous worker version restored and healthy")
    }
    Ok(())
}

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
    let worker = if check { None } else { running_worker(&exe) };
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
            if let Some(node) = &worker {
                if let Err(error) = activate_worker(
                    || restart_worker(node),
                    || upgrade::rollback(&exe).map(|_| ()),
                ).await {
                    eprintln!("error: {error:#}");
                    return 1;
                }
                println!("upgraded cuttle {from} -> {to}. Worker restarted and healthy");
                return 0;
            }
            println!("upgraded cuttle {from} → {to}");
            println!("previous binary: {}", backup.display());
            println!("a running stack keeps using the old code until `cuttle apply`");
            0
        }
        Ok(Report::RolledBack { restored, version }) => {
            if let Some(node) = &worker {
                if let Err(error) = restart_worker(node).await {
                    eprintln!("restored {version}, but worker restart failed: {error:#}");
                    return 1;
                }
                println!("restored cuttle {version}. Worker restarted and healthy");
                return 0;
            }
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
    no_daemon: bool,
    doctor: bool,
    dry_run: bool,
    no_engines: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    run_stack(init, no_daemon, doctor, dry_run, no_engines, explicit, false).await
}

// Called under EditLock for real starts. Keep migrations in the candidate
// until the full render succeeds, even if the source needed no migration.
fn prepare_stack(path: &Path, dry_run: bool) -> anyhow::Result<crate::schema::Site> {
    if dry_run {
        return Ok(load_and_validate(path)?);
    }
    let original = std::fs::read_to_string(path)?;
    let old: serde_yaml_ng::Value = serde_yaml_ng::from_str(&original)?;
    let mut raw = old.clone();
    crate::migration::migrate_local_value(&mut raw)?;
    let site = crate::cluster_edit::checked_site(path, &raw, old != raw)?;
    let out = crate::apply::rendered_dir(path);
    crate::apply::publish(&site, &out, || {
        if old != raw {
            let text = crate::cluster_edit::edited_text(&original, &raw)?;
            crate::cluster_edit::write_locked(path, &text, false)?;
        }
        Ok(())
    })?;
    Ok(site)
}

async fn run_stack(
    init: bool,
    no_daemon: bool,
    doctor: bool,
    dry_run: bool,
    no_engines: bool,
    explicit: Option<PathBuf>,
    restart: bool,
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
        let raw = {
            let info = probe().await;
            if info.backends.is_empty() {
                print_no_engines();
                return 1;
            }
            let starter = local_starter(&info, false);
            if starter["models"].get("replace-me").is_some() {
                eprintln!("No usable chat model found. Run `cuttle setup` to choose and download one.");
                return 1;
            }
            serde_yaml_ng::to_value(starter)
        };
        let result = (|| -> anyhow::Result<()> {
            let raw = raw?;
            crate::cluster_edit::validate_yaml_value(&cluster_path, &raw)?;
            if dry_run {
                println!("Would initialise {}. Nothing written.", cluster_path.display());
            } else {
                if let Some(parent) = cluster_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                crate::cluster_edit::apply_yaml_value(&cluster_path, raw, "Initialise cluster")?;
                println!("wrote {}", cluster_path.display());
            }
            Ok(())
        })();
        if let Err(e) = result {
            eprintln!("error: {e}");
            return 1;
        }
        if dry_run {
            return 0;
        }
    }

    let edit_lock = if dry_run {
        None
    } else {
        match crate::cluster_edit::EditLock::acquire(&cluster_path) {
            Ok(lock) => Some(lock),
            Err(e) => {
                eprintln!("cannot prepare cluster: {e}");
                return 1;
            }
        }
    };
    let site = match prepare_stack(&cluster_path, dry_run) {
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

    let out = crate::apply::rendered_dir(&cluster_path);
    match ensure_master_key(&cluster_path) {
        Ok(_) => (),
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

    if restart {
        let stopped = daemon.stop_children();
        if !stopped.unverifiable.is_empty() {
            eprintln!("cannot verify service ownership: {}. Check cuttle status before retrying cuttle apply", stopped.unverifiable.join(", "));
            return 1;
        }
    }
    drop(edit_lock);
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
    println!("  clients    cuttle connect");
    println!("  stop       cuttle down");

    if doctor {
        let (rows, ok) = run_doctor(&site).await;
        println!();
        print_report(&rows);
        if !ok {
            println!("\nwarning: stack is running, but some backends are unreachable; see above");
        }
    }
    if restart && harness_sync(&site, false) != 0 {
        eprintln!("stack restarted but client sync failed. Fix the reported errors and run cuttle harness sync");
        return 1;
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
    let site = match load_and_validate(&cluster) {
        Ok(site) => site,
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
        let request = client.post(&url).timeout(Duration::from_secs(60));
        let request = if label == "router" {
            crate::credentials::router(request, &site)
        } else {
            crate::credentials::controller(request, Some(&cluster))
        };
        match request.send().await {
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
    println!("applying {}…", cluster.display());
    run_stack(false, no_daemon, true, false, false, Some(cluster), true).await
}
fn print_no_engines() {
    eprintln!("Run `cuttle setup` to choose and install a model.");
    eprintln!("No inference engine detected on this machine.");
    eprintln!();
    eprintln!("Install one, then re-run `cuttle up --init`:");
    eprintln!("  Ollama      brew install ollama   (or https://ollama.com/download)");
    eprintln!("  llama.cpp   cuttle engine install");
    eprintln!("  LM Studio   https://lmstudio.ai   (start its local server)");
    eprintln!();
}

#[cfg(test)]
mod worker_upgrade_tests {
    use super::*;

    #[test]
    fn preflight_rejects_invalid_or_unrenderable_stack_before_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cluster.yaml");
        std::fs::write(&path, "models: {}\nrouting: {tiers: {normal: [missing]}}\n").unwrap();
        assert!(prepare_stack(&path, false).is_err());
        assert!(!dir.path().join("rendered").exists());

        let source = include_str!("../../examples/ollama-only/cluster.yaml")
            .replace("gateway:\n", "gateway:\n  local_only: true\n");
        std::fs::write(&path, &source).unwrap();
        std::fs::create_dir_all(dir.path().join("rendered/controller.json")).unwrap();
        assert!(prepare_stack(&path, false).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), source);
    }

    #[test]
    fn only_restart_the_service_bound_to_the_upgraded_binary() {
        let exe = Path::new("/opt/worker/cuttle");
        assert!(worker_unit_matches(&crate::agent::render_agent_systemd_unit("/opt/worker/cuttle"), exe));
        assert!(worker_unit_matches(&crate::agent::render_agent_launchd_plist("/opt/worker/cuttle", Path::new("/tmp"), Path::new("/tmp")), exe));
        assert!(!worker_unit_matches("ExecStart=/opt/worker/cuttle-old agent run", exe));
        assert!(!worker_unit_matches("ExecStart=/opt/worker/cuttle up", exe));
    }

    #[tokio::test]
    async fn failed_worker_upgrade_restores_binary_and_restarts_previous_version() {
        use std::cell::Cell;
        let attempts = Cell::new(0);
        let restored = Cell::new(false);
        let result = activate_worker(
            || {
                attempts.set(attempts.get() + 1);
                std::future::ready(if restored.get() { Ok(()) } else { Err(anyhow::anyhow!("health failed")) })
            },
            || { restored.set(true); Ok(()) },
        ).await;
        assert!(result.unwrap_err().to_string().contains("restored"));
        assert_eq!(attempts.get(), 2);
    }
}
