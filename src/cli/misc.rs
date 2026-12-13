//! Misc command families: status, local-only mode, key/gateway/dashboard,
//! netcheck, and the `cuttle eval` replay types.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use crate::agent::load_enrollment_for_status;
use crate::cluster_edit::set_local_only;
use crate::daemon::{cluster_ports, resolve_cluster_path};
use crate::dashboard::run_dashboard_with_hook;
use crate::fit::{day1_tps_priors, DEFAULT_MIN_MEASURED_SAMPLES};
use crate::netcheck;
use crate::router::telemetry::load_persisted_stats;
use crate::schema::{load_and_validate, load_site};

use super::up::cmd_apply;
use super::{site_or_default, Apply, print_change};

pub(crate) async fn cmd_status(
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
pub(crate) async fn cmd_local(explicit: Option<PathBuf>, enabled: bool, no_apply: bool) -> i32 {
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
pub(crate) fn cmd_local_status(explicit: Option<PathBuf>) -> i32 {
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
pub(crate) fn cmd_key_rotate() -> i32 {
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
pub(crate) fn cmd_gateway(print: bool, docs: bool, explicit: Option<PathBuf>) -> i32 {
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
pub(crate) async fn cmd_dashboard(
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
pub(crate) async fn cmd_netcheck(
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
/// One entry of a `cuttle eval` prompts file (issue #20).
#[derive(serde::Deserialize)]
pub(crate) struct EvalExpect {
    tier: Option<String>,
    model: Option<String>,
}

#[derive(serde::Deserialize)]
pub(crate) struct EvalEntry {
    pub(crate) prompt: String,
    expect: EvalExpect,
}

#[derive(serde::Deserialize)]
struct EvalFile {
    prompts: Vec<EvalEntry>,
}

/// Parse a prompts file as either a `prompts:` mapping or a bare list.
pub(crate) fn parse_eval_file(text: &str) -> Result<Vec<EvalEntry>, String> {
    if let Ok(file) = serde_yaml_ng::from_str::<EvalFile>(text) {
        return Ok(file.prompts);
    }
    serde_yaml_ng::from_str::<Vec<EvalEntry>>(text)
        .map_err(|e| e.to_string())
}

/// One replayed prompt: the expectation, what the router actually decided,
/// and whether the row passes.
pub(crate) struct EvalRow {
    pub(crate) prompt: String,
    expect_tier: Option<String>,
    expect_model: Option<String>,
    actual_tier: Option<String>,
    actual_model: Option<String>,
    pass: bool,
}

/// Diff one router `route()` result against its expectation. Tier mismatch
/// always fails; model mismatch fails only when `expect.model` is given.
pub(crate) fn eval_check(entry: &EvalEntry, result: &Value) -> EvalRow {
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
pub(crate) fn eval_exit_code(rows: &[EvalRow]) -> i32 {
    if rows.iter().any(|r| !r.pass) {
        1
    } else {
        0
    }
}

pub(crate) fn eval_render_table(rows: &[EvalRow]) -> String {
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

pub(crate) fn eval_render_json(rows: &[EvalRow]) -> String {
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

}
