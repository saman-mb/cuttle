//! End-to-end PTY tests for the interactive `cuttle top` dashboard.
//!
//! These run the real binary in a real pseudo-terminal (termlens) — the
//! layer in-process snapshots cannot see: raw mode, the alternate screen,
//! the terminal being restored on quit, and key handling as the terminal
//! encodes it. Hermetic: each test points CUTTLE_CLUSTER at a throwaway
//! cluster.yaml in a temp dir with bogus ports, so no live cluster state,
//! telemetry or files outside the test are read.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use termlens::{Key, Screen, Terminal};

const CLUSTER_YAML_TMPL: &str = "version: 2\nname: hermetic-tui\ngateway:\n  port: {router}\n  controller_port: {controller}\n  litellm_port: {controller}\nhosts: {{}}\nmodels: {{}}\n";

const STATE_JSON: &str = r#"{
  "backends": {
    "nodeA/llama_swap": {
      "host": "nodeA",
      "backend": "llama_swap",
      "pid": 4242,
      "models": [{"id": "alpha-7b", "size_gb": 12.5, "idle_seconds": 10}]
    },
    "nodeB/mtplx": {
      "host": "nodeB",
      "backend": "mtplx",
      "pid": 4243,
      "models": [{"id": "beta-13b", "size_gb": 20.0, "idle_seconds": 5}]
    }
  },
  "models": {
    "alpha-7b": {
      "memory_gb": 12.5,
      "placements": [
        {"host": "nodeA", "backend": "llama_swap", "model_id": "alpha-7b", "kind": "routed"}
      ]
    },
    "beta-13b": {
      "memory_gb": 20.0,
      "placements": [
        {"host": "nodeB", "backend": "mtplx", "model_id": "beta-13b", "kind": "routed"}
      ]
    }
  }
}"#;

/// Serve a canned /state (and {}) responses on an ephemeral local port.
/// The listener thread is detached and lives as long as the test process —
/// each test only needs one and the OS reclaims it at exit.
fn start_stub_state() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind stub");
    let port = listener.local_addr().expect("local addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let request = String::from_utf8_lossy(&buf[..n]);
            let path = request.split(' ').nth(1).unwrap_or("/");
            let body = if path == "/state" {
                STATE_JSON
            } else {
                "{}"
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });
    port
}

fn cluster_yaml(port: u16) -> String {
    CLUSTER_YAML_TMPL
        .replace("{router}", &port.to_string())
        .replace("{controller}", &port.to_string())
}

fn spawn(cluster_yaml: &str) -> termlens::Result<(tempfile::TempDir, Terminal)> {
    let dir = tempfile::tempdir().expect("tempdir");
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(&cluster, cluster_yaml).expect("write cluster.yaml");
    let t = Terminal::builder()
        .size(100, 32)
        .env_clear()
        .timeout(Duration::from_secs(10))
        .env("CUTTLE_CLUSTER", cluster.to_str().unwrap())
        .env("CUTTLE_NO_MOTION", "1")
        .args(["top"])
        .spawn(env!("CARGO_BIN_EXE_cuttle"))?;
    Ok((dir, t))
}

/// Render test that doesn't need content: bogus ports, unreachable backend.
fn spawn_empty() -> termlens::Result<(tempfile::TempDir, Terminal)> {
    spawn(&cluster_yaml(19998))
}

/// A stub /state server so the dashboard shows deterministic contents.
fn spawn_stubbed() -> termlens::Result<(tempfile::TempDir, Terminal)> {
    let port = start_stub_state();
    spawn(&cluster_yaml(port))
}

/// The row in the models table carrying the highlight marker for the row
/// that mentions `needle`. The other panes repeat the name too (the backends
/// pane shows the loaded model id, the drawer repeats the selected model),
/// so only rows carrying the model's status column are considered.
fn marker_row_for(s: &Screen, needle: &str) -> Option<usize> {
    s.find_all(needle).into_iter().find_map(|(row, _col)| {
        let text = s.row_text(row);
        (text.contains("›") && text.contains("loaded")).then(|| usize::from(row))
    })
}

#[test]
fn tui_renders_and_quits_cleanly() -> termlens::Result<()> {
    let (_dir, mut t) = spawn_empty()?;
    t.wait_until(|s| s.contains("Backends"))?;
    let s = t.screen();
    assert!(
        s.alternate_screen(),
        "TUI did not enable the alternate screen:\n{s}"
    );
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "exit status: {status}");
    assert!(
        !t.screen().alternate_screen(),
        "terminal left in the alternate screen"
    );
    Ok(())
}

#[test]
fn tui_metrics_toggles_via_key() -> termlens::Result<()> {
    let (_dir, mut t) = spawn_empty()?;
    t.wait_until(|s| s.contains("Backends"))?;
    t.send(Key::Char('m'))?;
    t.wait_until(|s| s.contains("cuttle metrics"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "exit status: {status}");
    assert!(
        !t.screen().alternate_screen(),
        "terminal left in the alternate screen"
    );
    Ok(())
}

#[test]
fn tui_help_modal_opens_and_closes_via_keys() -> termlens::Result<()> {
    let (_dir, mut t) = spawn_stubbed()?;
    t.wait_until(|s| s.contains("alpha-7b"))?;

    t.send(Key::Char('?'))?;
    t.wait_until(|s| s.contains("Shortcuts & Mouse") && s.contains("Move selection"))?;

    t.send(Key::Esc)?;
    t.wait_until(|s| s.contains("Backends") && !s.contains("Shortcuts & Mouse"))?;

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "exit status: {status}");
    assert!(
        !t.screen().alternate_screen(),
        "terminal left in the alternate screen"
    );
    Ok(())
}

#[test]
fn tui_down_arrow_moves_the_selected_model() -> termlens::Result<()> {
    let (_dir, mut t) = spawn_stubbed()?;
    // Wait for the highlighted alpha row, not just for the model name in
    // the (faster-rendering) backends pane.
    t.wait_until(|s| marker_row_for(s, "alpha-7b").is_some())?;
    let before = t.screen();
    assert!(
        marker_row_for(&before, "alpha-7b").is_some(),
        "alpha row should carry the highlight marker:\n{before}"
    );

    t.send(Key::Down)?;
    t.wait_until(|s| marker_row_for(s, "beta-13b").is_some())?;
    let after = t.screen();
    assert!(
        !marker_row_for(&after, "alpha-7b").is_some(),
        "highlight should have moved off alpha-7b:\n{after}"
    );

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "exit status: {status}");
    assert!(
        !t.screen().alternate_screen(),
        "terminal left in the alternate screen"
    );
    Ok(())
}
