//! Tests for the admin screen (#115): pure functions in src/tui/admin.rs plus
//! the app-level unmask toggle. No full TUI harness needed.

use super::*;
use crate::schema::{MasterKeySource, Site};
use crate::tui::admin::{
    harness_cards, harness_file_text, harness_status, mask_key, rendered_dir, source_label,
    sync_harness, Harness, HarnessStatus,
};

fn admin_app() -> CuttleApp {
    CuttleApp::new("test-cluster", true)
}

fn test_site() -> Site {
    let yaml = r#"
version: 2
hosts:
  studio:
    os: macos
    memory_gb: 64
    backend:
      llama_swap: {gateway_url: "http://127.0.0.1:8080/v1"}
models:
  workhorse:
    memory_gb: 20
    placements:
      - host: studio
        backend: llama_swap
        model_id: workhorse
gateway:
  master_key: sk-cuttle-testkey1234567890abcd
"#;
    let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
    Site::from_value("test-cluster.yaml", raw).unwrap()
}

// ---------------------------------------------------------------------------
// mask_key
// ---------------------------------------------------------------------------

#[test]
fn mask_key_keeps_first_8_and_last_4() {
    let masked = mask_key("sk-cuttle-abcdefghij1234");
    assert_eq!(masked, "sk-cuttl…1234");
    assert!(!masked.contains("abcdefghij"));
}

#[test]
fn mask_key_fully_masks_short_keys() {
    assert_eq!(mask_key("sk-cuttle"), "*********");
    assert_eq!(mask_key(""), "");
}

// ---------------------------------------------------------------------------
// source_label
// ---------------------------------------------------------------------------

#[test]
fn source_label_covers_all_resolution_sources() {
    assert!(source_label(MasterKeySource::Env).contains("CUTTLE_MASTER_KEY"));
    assert!(source_label(MasterKeySource::File).contains("master.key"));
    assert!(source_label(MasterKeySource::ClusterYaml).contains("cluster.yaml"));
}

// ---------------------------------------------------------------------------
// harness card status logic (pure)
// ---------------------------------------------------------------------------

#[test]
fn harness_status_in_sync_when_disk_matches_render() {
    let rendered = "{\n  \"a\": 1\n}\n";
    assert_eq!(
        harness_status(rendered, Some(rendered)),
        HarnessStatus::InSync
    );
}

#[test]
fn harness_status_would_change_on_diff_or_missing_file() {
    let rendered = "{\n  \"a\": 1\n}\n";
    assert_eq!(
        harness_status(rendered, Some("{\n  \"a\": 2\n}\n")),
        HarnessStatus::WouldChange
    );
    assert_eq!(harness_status(rendered, None), HarnessStatus::WouldChange);
}

#[test]
fn harness_file_text_matches_render_all_write_json_format() {
    // render_all's write_json: serde_json pretty + trailing newline.
    let doc = serde_json::json!({"providers": {"gateway": {"name": "g"}}});
    let text = harness_file_text(&doc);
    assert!(text.ends_with('\n'));
    assert_eq!(
        text,
        format!("{}\n", serde_json::to_string_pretty(&doc).unwrap())
    );
}

#[test]
fn codex_card_is_never_managed() {
    assert_eq!(Harness::Codex.target_file(), None);
    assert!(Harness::Codex.render_doc(&test_site()).is_none());
    assert_eq!(Harness::Codex.name(), "Codex");
    assert_eq!(HarnessStatus::Unmanaged.label(), "not managed");
}

#[test]
fn harness_cards_reports_status_against_disk() {
    let dir = tempfile::tempdir().unwrap();
    let outdir = dir.path().join("rendered");
    let site = test_site();

    // Nothing on disk yet: both managed harnesses would change, Codex unmanaged.
    let cards = harness_cards(&site, &outdir);
    assert_eq!(cards.len(), 3);
    assert_eq!(cards[0].harness, Harness::Pi);
    assert_eq!(cards[0].status, HarnessStatus::WouldChange);
    assert_eq!(cards[1].harness, Harness::Opencode);
    assert_eq!(cards[1].status, HarnessStatus::WouldChange);
    assert_eq!(cards[2].harness, Harness::Codex);
    assert_eq!(cards[2].status, HarnessStatus::Unmanaged);

    // Sync Pi, then its card flips to in-sync while OpenCode still would change.
    let path = sync_harness(&site, Harness::Pi, &outdir).unwrap();
    assert_eq!(path, outdir.join("harness-pi.json"));
    let cards = harness_cards(&site, &outdir);
    assert_eq!(cards[0].status, HarnessStatus::InSync);
    assert_eq!(cards[1].status, HarnessStatus::WouldChange);
}

#[test]
fn sync_harness_refuses_unmanaged_and_never_writes_other_slices() {
    let dir = tempfile::tempdir().unwrap();
    let outdir = dir.path().join("rendered");
    let site = test_site();
    let err = sync_harness(&site, Harness::Codex, &outdir).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    sync_harness(&site, Harness::Pi, &outdir).unwrap();
    assert!(!outdir.join("litellm.yaml").exists());
    assert!(!outdir.join("controller.json").exists());
}

#[test]
fn rendered_dir_sits_next_to_the_cluster_file() {
    let dir = tempfile::tempdir().unwrap();
    let cluster = dir.path().join("cluster.yaml");
    assert_eq!(rendered_dir(&cluster), dir.path().join("rendered"));
}

// ---------------------------------------------------------------------------
// app-level: unmask toggle + mode entry
// ---------------------------------------------------------------------------

#[test]
fn admin_toggle_turns_on_and_off() {
    let mut app = admin_app();
    assert!(!app.admin_mode);
    app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE));
    assert!(app.admin_mode);
    // Entering admin clears the other fullscreen modes.
    app.metrics_mode = true;
    app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE));
    assert!(!app.admin_mode);
}

#[test]
fn unmask_toggle_flips_admin_key_revealed() {
    let mut app = admin_app();
    app.admin_mode = true;
    assert!(!app.admin_key_revealed);
    app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
    assert!(app.admin_key_revealed);
    app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
    assert!(!app.admin_key_revealed);
}

#[test]
fn harness_selection_wraps_across_cards() {
    let mut app = admin_app();
    app.admin_mode = true;
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.admin_harness_idx, 1);
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.admin_harness_idx, 2);
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.admin_harness_idx, 0);
    // Up clamps at the first card rather than wrapping backwards.
    app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
    assert_eq!(app.admin_harness_idx, 0);
}

#[test]
fn esc_leaves_admin_mode() {
    let mut app = admin_app();
    app.admin_mode = true;
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.admin_mode);
}
