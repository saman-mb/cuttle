//! End-to-end PTY tests for the interactive `cuttle top` dashboard.
//!
//! These run the real binary in a real pseudo-terminal (termlens) — the
//! layer in-process snapshots cannot see: raw mode, the alternate screen,
//! and the terminal being restored on quit. Hermetic: each test points
//! CUTTLE_CLUSTER at a minimal throwaway cluster.yaml in a temp dir, so
//! no live cluster state, telemetry or files outside the test are read.

use std::time::Duration;

use termlens::{Key, Terminal};

const CLUSTER_YAML: &str = "version: 2\nname: hermetic-tui\ngateway:\n  port: 19998\n  controller_port: 19997\n  litellm_port: 19996\nhosts: {}\nmodels: {}\n";

fn spawn() -> termlens::Result<(tempfile::TempDir, Terminal)> {
    let dir = tempfile::tempdir().expect("tempdir");
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(&cluster, CLUSTER_YAML).expect("write cluster.yaml");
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

#[test]
fn tui_renders_and_quits_cleanly() -> termlens::Result<()> {
    let (_dir, mut t) = spawn()?;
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
    let (_dir, mut t) = spawn()?;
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
