use cuttle::netcheck::{
    classify_local_env, classify_probe, format_report, parse_target, ArpStatus, LocalInterface,
    NetcheckReport, NetworkEnv, ProbeObservation, TcpOutcome, VerdictKind,
};
use serde_json::Value;
use std::net::TcpListener;
use std::process::Command;
use tempfile::TempDir;

fn cuttle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cuttle")
}

fn lan_env() -> NetworkEnv {
    NetworkEnv {
        has_default_route: true,
        default_gateway: Some("10.0.0.1".to_string()),
        default_interface: Some("en0".to_string()),
        local_interfaces: vec![LocalInterface {
            name: "en0".to_string(),
            ip: "10.0.0.30".parse().unwrap(),
            prefix_len: 24,
        }],
        tailscale_up: false,
        launchd_managed: false,
    }
}

fn offline_env() -> NetworkEnv {
    NetworkEnv {
        has_default_route: false,
        default_gateway: None,
        default_interface: None,
        local_interfaces: vec![],
        tailscale_up: false,
        launchd_managed: false,
    }
}

#[test]
fn acceptance_every_failure_mode_prints_named_cause_and_one_fix_without_tcpdump() {
    let cases = vec![
        (
            "no default route",
            VerdictKind::NoDefaultRoute,
            classify_probe(
                &parse_target("10.0.0.50:8099", None, None).unwrap(),
                &offline_env(),
                &ProbeObservation::Probed {
                    resolved_ip: "10.0.0.50".parse().unwrap(),
                    tcp: TcpOutcome::NetworkUnreachable,
                    ping_ok: Some(false),
                    arp: ArpStatus::Unknown,
                },
            ),
        ),
        (
            "no default route",
            VerdictKind::NoDefaultRoute,
            classify_local_env(&offline_env()),
        ),
        (
            "different subnet",
            VerdictKind::DifferentSubnet,
            classify_probe(
                &parse_target("192.168.50.10:8099", None, None).unwrap(),
                &lan_env(),
                &ProbeObservation::Probed {
                    resolved_ip: "192.168.50.10".parse().unwrap(),
                    tcp: TcpOutcome::TimedOut,
                    ping_ok: Some(false),
                    arp: ArpStatus::Unknown,
                },
            ),
        ),
        (
            "AP isolation",
            VerdictKind::ApIsolation,
            classify_probe(
                &parse_target("10.0.0.50:8099", None, None).unwrap(),
                &lan_env(),
                &ProbeObservation::Probed {
                    resolved_ip: "10.0.0.50".parse().unwrap(),
                    tcp: TcpOutcome::HostUnreachable,
                    ping_ok: Some(false),
                    arp: ArpStatus::Incomplete,
                },
            ),
        ),
        (
            "firewall refusing port",
            VerdictKind::FirewallRefusingPort,
            classify_probe(
                &parse_target("10.0.0.50:8099", None, None).unwrap(),
                &lan_env(),
                &ProbeObservation::Probed {
                    resolved_ip: "10.0.0.50".parse().unwrap(),
                    tcp: TcpOutcome::ConnectionRefused,
                    ping_ok: None,
                    arp: ArpStatus::Unknown,
                },
            ),
        ),
        (
            "firewall refusing port",
            VerdictKind::FirewallRefusingPort,
            classify_probe(
                &parse_target("10.0.0.50:8099", None, None).unwrap(),
                &lan_env(),
                &ProbeObservation::Probed {
                    resolved_ip: "10.0.0.50".parse().unwrap(),
                    tcp: TcpOutcome::TimedOut,
                    ping_ok: Some(true),
                    arp: ArpStatus::Resolved,
                },
            ),
        ),
        (
            "tailscale down",
            VerdictKind::TailscaleDown,
            classify_probe(
                &parse_target("100.64.0.10:8099", None, None).unwrap(),
                &lan_env(),
                &ProbeObservation::Probed {
                    resolved_ip: "100.64.0.10".parse().unwrap(),
                    tcp: TcpOutcome::TimedOut,
                    ping_ok: Some(false),
                    arp: ArpStatus::Unknown,
                },
            ),
        ),
        (
            "DNS resolution failed",
            VerdictKind::DnsFailure,
            classify_probe(
                &parse_target("ghost.local:8099", None, None).unwrap(),
                &lan_env(),
                &ProbeObservation::DnsFailed {
                    reason: "host not found".to_string(),
                },
            ),
        ),
    ];

    for (expected_cause, expected_verdict, result) in cases {
        assert!(!result.ok, "case {expected_cause} should fail");
        assert_eq!(result.verdict, expected_verdict);
        assert!(
            result.cause.contains(expected_cause),
            "expected cause '{}' to contain '{}'",
            result.cause,
            expected_cause
        );
        let fix = result
            .fix
            .as_deref()
            .expect("failure verdict must provide a fix");
        assert!(!fix.trim().is_empty());
        assert!(!fix.contains('\n'), "expected one single-line fix, got: {fix}");

        let rendered = format_report(&NetcheckReport {
            ok: false,
            network: lan_env(),
            results: vec![result.clone()],
        });
        assert!(
            !rendered.to_ascii_lowercase().contains("tcpdump"),
            "output must never mention tcpdump:\n{rendered}"
        );
        assert!(rendered.contains("FAIL "));
        assert!(rendered.contains(expected_cause));
        assert_eq!(
            rendered.matches("fix:").count(),
            1,
            "expected exactly one fix line per verdict:\n{rendered}"
        );
    }
}

#[test]
fn cli_netcheck_live_loopback_reachable_and_refused_port() {
    let help = Command::new(cuttle_bin())
        .args(["netcheck", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help_txt = String::from_utf8_lossy(&help.stdout);
    assert!(help_txt.contains("--port"));
    assert!(help_txt.contains("--json"));
    assert!(help_txt.contains("--cluster"));

    // 1. Live reachable listener on loopback
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let open_port = listener.local_addr().unwrap().port();

    let ok_out = Command::new(cuttle_bin())
        .args(["netcheck", &format!("127.0.0.1:{open_port}")])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(ok_stdout.contains("OK"), "stdout: {ok_stdout}");
    assert!(ok_stdout.contains("reachable"), "stdout: {ok_stdout}");

    let ok_json = Command::new(cuttle_bin())
        .args(["netcheck", "127.0.0.1", "--port", &open_port.to_string(), "--json"])
        .output()
        .unwrap();
    assert!(ok_json.status.success());
    let parsed: Value = serde_json::from_slice(&ok_json.stdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(true));
    assert_eq!(parsed["results"][0]["verdict"], Value::String("reachable".into()));

    // 2. Closed loopback port -> exit 1, named cause + single fix, no tcpdump
    drop(listener);
    let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    let fail_out = Command::new(cuttle_bin())
        .args(["netcheck", &format!("http://127.0.0.1:{closed_port}")])
        .output()
        .unwrap();
    assert!(!fail_out.status.success(), "expected exit 1 on refused port");
    let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
    assert!(fail_stdout.contains("FAIL"), "stdout: {fail_stdout}");
    assert!(
        fail_stdout.contains("firewall refusing port"),
        "stdout: {fail_stdout}"
    );
    assert_eq!(fail_stdout.matches("fix:").count(), 1, "stdout: {fail_stdout}");
    assert!(!fail_stdout.to_ascii_lowercase().contains("tcpdump"));

    let fail_json = Command::new(cuttle_bin())
        .args([
            "netcheck",
            "127.0.0.1",
            "--port",
            &closed_port.to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!fail_json.status.success());
    let parsed_fail: Value = serde_json::from_slice(&fail_json.stdout).unwrap();
    assert_eq!(parsed_fail["ok"], Value::Bool(false));
    assert_eq!(
        parsed_fail["results"][0]["verdict"],
        Value::String("firewall_refusing_port".into())
    );
    assert_eq!(
        parsed_fail["results"][0]["cause"],
        Value::String("firewall refusing port".into())
    );
    let fix = parsed_fail["results"][0]["fix"].as_str().unwrap();
    assert!(!fix.is_empty());
    assert!(!fix.to_ascii_lowercase().contains("tcpdump"));
}

#[test]
fn cli_netcheck_reads_enrolled_coordinator_from_node_json() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let tmp = TempDir::new().unwrap();
    let agent_dir = tmp.path().join(".cuttle").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("node.json"),
        format!(r#"{{"coordinator_url": "http://127.0.0.1:{port}", "node_name": "worker-1"}}"#),
    )
    .unwrap();

    let out = Command::new(cuttle_bin())
        .args(["netcheck", "--json"])
        .env("HOME", tmp.path())
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected exit 0, stdout: {}, stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(true));
    assert!(
        parsed["results"][0]["label"]
            .as_str()
            .unwrap()
            .contains("coordinator"),
        "expected coordinator label: {parsed}"
    );
    drop(listener);
}

#[test]
fn cli_netcheck_reads_cluster_yaml_and_skips_local_supervised_backends() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let open_port = listener.local_addr().unwrap().port();

    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let supervised_closed_port = closed.local_addr().unwrap().port();
    drop(closed);

    let tmp = TempDir::new().unwrap();
    let cluster_path = tmp.path().join("cluster.yaml");
    std::fs::write(
        &cluster_path,
        format!(
            r#"version: 2
name: test-cluster
hosts:
  primary:
    os: macos
    memory_gb: 64
    backend:
      omlx:
        control_url: http://127.0.0.1:{open_port}
        gateway_url: http://127.0.0.1:{open_port}/v1
      local_llama:
        kind: supervised
        control_url: http://127.0.0.1:{supervised_closed_port}
        gateway_url: http://127.0.0.1:{supervised_closed_port}/v1
models: {{}}
routing:
  tiers: {{}}
"#
        ),
    )
    .unwrap();

    let out = Command::new(cuttle_bin())
        .args([
            "netcheck",
            "--cluster",
            cluster_path.to_str().unwrap(),
            "--json",
        ])
        .env("HOME", tmp.path())
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected exit 0, stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(true));
    let results = parsed["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["label"], Value::String("primary/omlx".into()));
    drop(listener);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_cli_compares_the_controller_with_a_successful_local_check() {
    use axum::{routing::get, Json, Router};
    use serde_json::json;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route("/state", get(move || async move {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            Json(json!({"ts":now, "backends":{"peer/omlx":{
                "control_url":format!("http://127.0.0.1:{port}"), "probed_at":now,
                "error":"tcp connect error: No route to host (os error 65)"
            }}}))
        }))
        .fallback(|| async { Json(json!({"models":[], "data":[]})) });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("cluster.yaml");
    std::fs::write(&path, format!(r#"version: 2
gateway:
  port: {port}
  controller_port: {port}
hosts:
  peer:
    os: macos
    memory_gb: 64
    backend:
      omlx:
        control_url: http://127.0.0.1:{port}
        gateway_url: http://127.0.0.1:{port}/v1
models:
  small:
    memory_gb: 1
    placements:
      - host: peer
        backend: omlx
        model_id: small
routing:
  tiers:
    normal: [small]
"#)).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(cuttle_bin()).args(args).arg("--json")
            .env("HOME", tmp.path()).current_dir(tmp.path()).output().unwrap();
        let body: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stderr))
        });
        (out.status.success(), body)
    };
    let (ok, direct) = run(&["netcheck", &format!("127.0.0.1:{port}")]);
    assert!(ok && direct["ok"] == true);
    let (ok, net) = run(&["netcheck", "--cluster", path.to_str().unwrap()]);
    assert!(!ok && net["ok"] == false, "{net}");
    assert_eq!(net["results"][0]["ok"], true);
    assert_eq!(net["results"][1]["verdict"], "controller_mismatch");
    assert_eq!(net["results"][1]["label"], "peer/omlx controller");
    let (ok, report) = run(&["doctor", path.to_str().unwrap()]);
    assert!(!ok && report["all_ok"] == false);
    let rows = report["rows"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["name"]=="peer/omlx" && r["ok"]==true));
    let row = rows.iter().find(|r| r["name"]=="peer/omlx controller").unwrap();
    assert_eq!(row["ok"], false);
    assert!(row["fix"].as_str().is_some_and(|s| s.contains("cuttle netcheck")));
    server.abort();
}
