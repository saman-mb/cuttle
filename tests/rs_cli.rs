use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

fn cuttle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cuttle")
}


/// Assert a spawned cuttle command succeeded, showing its output when it did
/// not (issue #85: a bare assert hides the reason).
fn assert_ok(out: &std::process::Output) {
    assert!(
        out.status.success(),
        "command failed ({}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn example(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name)
        .join("cluster.yaml")
}

#[test]
fn cli_version_and_no_args_help() {
    let ver = Command::new(cuttle_bin()).arg("--version").output().unwrap();
    assert_ok(&ver);
    assert!(String::from_utf8_lossy(&ver.stdout).contains("cuttle"));

    let bare = Command::new(cuttle_bin()).output().unwrap();
    assert_ok(&bare);
    assert!(String::from_utf8_lossy(&bare.stdout).contains("quick start:"));
}

#[test]
fn cli_node_install_and_purge_arg_wiring() {
    // Issue #104: `cuttle node install <host>` / `cuttle node purge <host>`.
    let help_install = Command::new(cuttle_bin())
        .args(["node", "install", "--help"])
        .output()
        .unwrap();
    assert_ok(&help_install);
    let help = String::from_utf8_lossy(&help_install.stdout);
    assert!(help.contains("--coordinator"), "{help}");
    assert!(help.contains("--ttl"), "{help}");
    assert!(help.contains("--json"), "{help}");

    let help_purge = Command::new(cuttle_bin())
        .args(["node", "purge", "--help"])
        .output()
        .unwrap();
    assert_ok(&help_purge);
    let help = String::from_utf8_lossy(&help_purge.stdout);
    assert!(help.contains("--keep-config"), "{help}");

    // --json mode issues a pairing code and returns before any ssh: the token
    // lands under the isolated HOME and the JSON reports host/code/coordinator.
    let dir = TempDir::new().unwrap();
    let out = Command::new(cuttle_bin())
        .args([
            "node",
            "install",
            "worker@testhost",
            "--coordinator",
            "http://10.0.0.30:8099",
            "--json",
        ])
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert_ok(&out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["host"], serde_json::json!("worker@testhost"));
    assert_eq!(v["coordinator_url"], serde_json::json!("http://10.0.0.30:8099"));
    assert!(v["code"].as_str().is_some_and(|c| !c.is_empty()), "{v}");
    assert!(dir.path().join(".cuttle").join("join-tokens.json").exists());
}

#[test]
fn cli_validate_render_and_dry_run() {
    let ex = example("single-mac");
    let val = Command::new(cuttle_bin())
        .args(["validate", ex.to_str().unwrap()])
        .output()
        .unwrap();
    assert_ok(&val);
    assert!(String::from_utf8_lossy(&val.stdout).contains("OK"));

    let out = TempDir::new().unwrap();
    let ren = Command::new(cuttle_bin())
        .args(["render", ex.to_str().unwrap(), "--out", out.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert_ok(&ren);
    assert!(out.path().join("litellm.yaml").exists());
    assert!(out.path().join("controller.json").exists());

    // up --dry-run on isolated temp cluster
    let dry = Command::new(cuttle_bin())
        .args(["up", "--dry-run", "--cluster", ex.to_str().unwrap()])
        .env("HOME", out.path())
        .env("CUTTLE_RUN_DIR", out.path().join("run"))
        .current_dir(out.path())
        .output()
        .unwrap();
    assert_ok(&dry);
    assert!(String::from_utf8_lossy(&dry.stdout).contains("cuttle-controller"));
    assert!(!out.path().join("rendered").exists());
}

#[test]
fn cli_skills_install_prompt_and_harness_dry_run() {
    let sk = Command::new(cuttle_bin())
        .args(["skills", "list"])
        .output()
        .unwrap();
    assert_ok(&sk);
    assert!(String::from_utf8_lossy(&sk.stdout).contains("cuttle-setup"));

    let pr = Command::new(cuttle_bin())
        .arg("install-prompt")
        .output()
        .unwrap();
    assert_ok(&pr);
    assert!(String::from_utf8_lossy(&pr.stdout).contains("x-served-model"));

    let tmp = TempDir::new().unwrap();
    let ex = example("single-mac");
    let har = Command::new(cuttle_bin())
        .args([
            "harness",
            "install",
            "pi",
            "--site",
            ex.to_str().unwrap(),
            "--pi-agent-dir",
            tmp.path().to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_ok(&har);
    assert!(String::from_utf8_lossy(&har.stdout).contains("cuttle/auto"));
    assert!(!tmp.path().join("cuttle-router.json").exists());
}

#[test]
fn up_starts_stopped_supervised_engine() {
    // Issue #38: cuttle up must launch local supervised engines, not leave
    // the cluster half-up after a reboot.
    let tmp = TempDir::new().unwrap();
    let ctrl = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let litellm = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let marker = tmp.path().join("engine-started");
    let yaml = format!(
        r#"
version: 2
gateway:
  port: {gw}
  controller_port: {ctrl}
  litellm_port: {litellm}
  master_key: sk-test
hosts:
  local:
    os: macos
    memory_gb: 64
    backend:
      mtplx:
        kind: supervised
        port: 18000
        command: "touch {marker}"
        gateway_url: "http://127.0.0.1:18000/v1"
        control_url: "http://127.0.0.1:18000"
models:
  m:
    memory_gb: 1
    placements:
      - host: local
        backend: mtplx
        model_id: m
routing:
  tiers:
    normal: [m]
"#,
        marker = marker.display()
    );
    let cluster = tmp.path().join("cluster.yaml");
    std::fs::write(&cluster, yaml).unwrap();
    // Hermetic: CI has no litellm install. A stub binary is enough; this test
    // only asserts that the supervised engine starts.
    let stub = tmp.path().join("stub-litellm");
    // Answers the litellm health path on the port it is given.
    std::fs::write(
        &stub,
        r#"#!/usr/bin/env python3
import http.server, socketserver, sys
port = int(sys.argv[sys.argv.index("--port") + 1])
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b"ok"
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass
socketserver.TCPServer.allow_reuse_address = True
with socketserver.TCPServer(("127.0.0.1", port), H) as httpd:
    httpd.serve_forever()
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // `cuttle up` detaches controller/router/litellm on purpose, so the test
    // owns the teardown: without it every run leaks a stack that outlives the
    // test binary (and keeps advertising itself over mDNS). CUTTLE_OWNER_PID
    // also kills those children if this test process is SIGKILL'd.
    let owner = std::process::id().to_string();
    let _down = DownOnDrop(cluster.clone(), tmp.path().to_path_buf(), stub.clone());
    let out = Command::new(cuttle_bin())
        .args(["up", "--no-daemon", "--no-doctor", "--cluster", cluster.to_str().unwrap()])
        .env("HOME", tmp.path())
        .env("CUTTLE_RUN_DIR", tmp.path().join("run"))
        .env("CUTTLE_NO_DISCOVERY", "1")
        .env("CUTTLE_LITELLM_BIN", &stub)
        .env("CUTTLE_OWNER_PID", &owner)
        .output()
        .unwrap();
    // Owner-watch wraps spawn in bash; the oneshot `touch` may land a beat
    // after `up` returns, so poll briefly instead of asserting instantly.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !marker.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        marker.exists(),
        "cuttle up must start the supervised engine:\nstatus: {}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Stops the detached stack a test started, even when the test panics.
struct DownOnDrop(PathBuf, PathBuf, PathBuf);

impl Drop for DownOnDrop {
    fn drop(&mut self) {
        let _ = Command::new(cuttle_bin())
            .args(["down", "--cluster", self.0.to_str().unwrap()])
            .env("HOME", &self.1)
            .env("CUTTLE_RUN_DIR", self.1.join("run"))
            .env("CUTTLE_NO_DISCOVERY", "1")
            // Same stub bin as `up`, so argv-match fallback can find litellm.
            .env("CUTTLE_LITELLM_BIN", &self.2)
            .output();
        // Belt-and-suspenders: if `down` missed a pidfile (or argv mismatch),
        // SIGKILL anything still recorded under this test's run dir.
        let run = self.1.join("run");
        if let Ok(entries) = std::fs::read_dir(&run) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let Ok(raw) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    continue;
                };
                if let Some(pid) = val.get("pid").and_then(|p| p.as_u64()) {
                    #[cfg(unix)]
                    {
                        let _ = nix::sys::signal::kill(
                            nix::unistd::Pid::from_raw(pid as i32),
                            nix::sys::signal::Signal::SIGKILL,
                        );
                    }
                }
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}
