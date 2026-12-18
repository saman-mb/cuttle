use super::*;
use ratatui::{backend::TestBackend, Terminal};
use std::fs;
fn fixture() -> (tempfile::TempDir, CuttleApp) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("demo.json"),
        r#"{"pool":"pool/local-worker","slots":2,"tasks":[
        {"id":"api","task":"Fix API","title":"API routing","state":"running","worker":"x"},
        {"id":"cli","task":"CLI tests","state":"running","worker":"y"},
        {"id":"docs","task":"Docs","state":"verified"}]}"#,
    )
    .unwrap();
    let mut app = CuttleApp::new("demo", true);
    app.swarm_mode = true;
    app.swarm.refresh(dir.path(), 1000);
    (dir, app)
}
fn draw(app: &CuttleApp, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| render_colony(app, f, f.area())).unwrap();
    term.backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect()
}
fn key(app: &mut CuttleApp, k: KeyCode) {
    app.handle_key(crossterm::event::KeyEvent::from(k));
}
#[test]
fn session_model_changes_and_expires() {
    let (dir, mut app) = fixture();
    let path = dir.path().join("demo.live.json");
    for model in ["first-model", "second-model"] {
        fs::write(
            &path,
            format!(r#"{{"run":"demo","brain":"{model}","updated_ms":1000,"workers":{{}}}}"#),
        )
        .unwrap();
        app.swarm.refresh(dir.path(), 1100);
        assert!(draw(&app, 120, 32).contains(model));
    }
    app.swarm.refresh(dir.path(), 90000);
    assert!(!draw(&app, 120, 32).contains("second-model"));
}
#[test]
fn selection_survives_switch_and_inspector_cycles() {
    let (_dir, mut app) = fixture();
    let neural = draw(&app, 124, 32);
    assert!(neural.contains("API routing") && neural.contains("CLI tests"));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Enter);
    assert!(draw(&app, 124, 32).contains("W02  CLI tests"));
    key(&mut app, KeyCode::Left);
    assert!(draw(&app, 124, 32).contains("W01  API routing"));
    key(&mut app, KeyCode::Esc);
    assert!(app.swarm_mode);
    key(&mut app, KeyCode::Char('h'));
    assert!(draw(&app, 124, 32).contains("Docs"));
    key(&mut app, KeyCode::Esc);
    assert!(!app.swarm_mode);
}
#[test]
fn resize_and_freeze() {
    let (dir, mut app) = fixture();
    key(&mut app, KeyCode::Char(' '));
    fs::remove_file(dir.path().join("demo.json")).unwrap();
    app.swarm.refresh(dir.path(), 2000);
    assert!(draw(&app, 120, 30).contains("API routing"));
    for k in [KeyCode::Tab, KeyCode::Tab, KeyCode::Enter] {
        key(&mut app, k);
        for (w, h) in [(2, 1), (20, 6), (45, 15), (80, 24), (128, 40)] {
            draw(&app, w, h);
        }
    }
}

#[test]
fn concurrent_heartbeats_do_not_switch_workers_or_override_a_pin() {
    let (dir, mut app) = fixture();
    let second = dir.path().join("new.json");
    fs::copy(dir.path().join("demo.json"), &second).unwrap();
    // Some filesystems timestamp the queue and both heartbeats in the same tick.
    let tick = UNIX_EPOCH + Duration::from_secs(1);
    for path in [&second, &dir.path().join("demo.json")] {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(tick)
            .unwrap();
    }
    for id in ["demo", "new"] {
        fs::write(
            dir.path().join(format!("{id}.live.json")),
            format!(r#"{{"run":"{id}","brain":"{id}","updated_ms":1000}}"#),
        )
        .unwrap();
        fs::File::options()
            .write(true)
            .open(dir.path().join(format!("{id}.live.json")))
            .unwrap()
            .set_modified(tick)
            .unwrap();
        app.swarm.refresh(dir.path(), 1200);
    }
    assert_eq!(app.swarm.run, "demo");
    key(&mut app, KeyCode::Char(']'));
    app.swarm.refresh(dir.path(), 1300);
    assert_eq!(app.swarm.run, "new");
    key(&mut app, KeyCode::Char('a'));
    app.swarm.refresh(dir.path(), 1400);
    assert!(app.swarm.pinned.is_none());
}

#[test]
fn no_queue_does_not_invent_workers() {
    let mut app = CuttleApp::new("test", true);
    app.swarm_mode = true;
    key(&mut app, KeyCode::Enter);
    assert!(!app.swarm.inspect);
    let frame = draw(&app, 120, 25);
    assert!(frame.contains("Awaiting coordinator") && !frame.contains("W01"));
}

#[test]
fn first_run_from_standby_is_the_newest() {
    let mut app = CuttleApp::new("test", true);
    app.swarm_mode = true;
    app.swarm.runs = vec!["recent".into(), "older".into()];
    key(&mut app, KeyCode::Char(']'));
    assert_eq!(app.swarm.pinned.as_deref(), Some("recent"));
    key(&mut app, KeyCode::Char(']'));
    assert_eq!(app.swarm.pinned.as_deref(), Some("older"));
}
