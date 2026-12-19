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
fn halftone_hub_keeps_live_model_between_assignments() {
    let (dir, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    key(&mut app, KeyCode::Char('d'));
    fs::write(dir.path().join("demo.json"), r#"{"pool":"demo","slots":2,"tasks":[]}"#).unwrap();
    fs::write(
        dir.path().join("demo.live.json"),
        r#"{"run":"demo","brain":"demo/Orca","updated_ms":1000}"#,
    ).unwrap();
    app.swarm.refresh(dir.path(), 1100);
    assert_eq!(draw(&app, 160, 50).matches("Orca").count(), 2);
    app.swarm.refresh(dir.path(), 90000);
    assert!(!draw(&app, 160, 50).contains("Orca"));
    assert!(!draw(&app, 160, 50).contains("Cluster"));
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
    app.swarm.map = Map::Neural;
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
    assert!(draw(&app, 124, 32).contains("Docs"));
    key(&mut app, KeyCode::Char('h'));
    assert!(!draw(&app, 124, 32).contains("Docs"));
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

#[test]
fn colony_clears_finished_workers_until_history_is_requested() {
    let (_dir, mut app) = fixture();
    app.swarm.queue.tasks[0].state = "verified".into();
    app.swarm.normalize();
    assert!(!draw(&app, 140, 36).contains("W01"));
    app.swarm.queue.tasks[1].state = "verified".into();
    app.swarm.normalize();
    let idle = draw(&app, 140, 36);
    assert!(idle.contains("3/3 verified"));
    assert!(!idle.contains("W01") && !idle.contains("API routing"));
    key(&mut app, KeyCode::Enter);
    assert!(!app.swarm.inspect);
    key(&mut app, KeyCode::Char('h'));
    assert!(draw(&app, 140, 36).contains("W03"));
    key(&mut app, KeyCode::Char('h'));
    assert!(app.swarm.visible().is_empty());
}

#[test]
fn dense_colony_shows_fifty_workers_and_keeps_selection_on_resize() {
    let (_dir, mut app) = fixture();
    app.swarm.queue.tasks = (0..50)
        .map(|_| serde_json::from_str(r#"{"id":"job","state":"running"}"#).unwrap())
        .collect();
    let frame = draw(&app, 200, 68);
    for id in 1..=50 {
        assert!(frame.contains(&format!("W{id:02}")), "missing worker {id}");
    }
    app.swarm.selected = 49;
    for (w, h) in [(72, 18), (86, 25), (140, 32), (200, 68)] {
        assert!(draw(&app, w, h).contains("W50"));
    }
}

#[test]
fn list_keeps_history_with_running_workers_first() {
    let (_dir, mut app) = fixture();
    app.swarm.queue.tasks[0].state = "verified".into();
    app.swarm.normalize();
    key(&mut app, KeyCode::BackTab);
    let list = draw(&app, 140, 36);
    assert!(list.find("CLI tests").unwrap() < list.find("API routing").unwrap());
    assert!(list.contains("running") && list.contains("verified"));
    key(&mut app, KeyCode::Down);
    assert_eq!(app.swarm.selected, 0);
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.swarm.selected, 1);
    assert!(!draw(&app, 140, 36).contains("W01"));
}

#[test]
fn review_failure_and_queue_are_distinct_from_retired_workers() {
    let (_, mut app) = fixture();
    for state in ["review", "failed", "queued", "blocked"] {
        app.swarm.queue.tasks[0].state = state.into();
        assert!(draw(&app, 130, 32).contains(state));
    }
    app.swarm.queue.tasks[0].state = "verified".into();
    app.swarm.normalize();
    assert!(!draw(&app, 130, 32).contains("API routing"));
}

#[test]
fn inspected_worker_can_finish_and_leave_the_map() {
    let (_dir, mut app) = fixture();
    app.swarm.reduced = false;
    draw(&app, 144, 34);
    key(&mut app, KeyCode::Enter);
    app.swarm.queue.tasks[0].state = "verified".into();
    app.swarm.normalize();
    assert!(draw(&app, 144, 34).contains("W01  API routing"));
    key(&mut app, KeyCode::Esc);
    app.swarm.tick(Duration::from_secs(1));
    let frame = draw(&app, 144, 34);
    assert!(!frame.contains("W01"));
    assert!(frame.contains("W02"));
    assert_eq!(app.swarm.selected, 1);
}

#[test]
fn focus_preserves_worker_and_restores_telemetry() {
    let (_dir, mut app) = fixture();
    key(&mut app, KeyCode::Down);
    assert!(draw(&app, 144, 34).contains("NODES"));
    key(&mut app, KeyCode::Char('f'));
    let focused = draw(&app, 144, 34);
    assert!(!focused.contains("NODES"));
    assert!(focused.contains("W02") && focused.contains("Restore"));
    key(&mut app, KeyCode::Enter);
    assert!(draw(&app, 144, 34).contains("W02  CLI tests"));
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('F'));
    assert!(draw(&app, 144, 34).contains("NODES"));
    assert_eq!(app.swarm.selected, 1);
}

#[test]
fn neural_motion_freezes_and_reduced_motion_stays_still() {
    let (_dir, mut app) = fixture();
    let still = draw(&app, 170, 50);
    app.swarm.tick(Duration::from_millis(800));
    assert_eq!(still, draw(&app, 170, 50));
    app.swarm.reduced = false;
    app.swarm.tick(Duration::from_millis(800));
    assert!(still != draw(&app, 170, 50));
    key(&mut app, KeyCode::Char(' '));
    let frozen = draw(&app, 170, 50);
    app.swarm.tick(Duration::from_secs(2));
    assert_eq!(frozen, draw(&app, 170, 50));
}

#[test]
fn complete_shows_queue_elapsed_only_with_known_times() {
    let (_dir, mut app) = fixture();
    for task in &mut app.swarm.queue.tasks {
        task.state = "verified".into();
        task.started_ms = Some(5000);
        task.ended_ms = Some(77000);
    }
    app.swarm.normalize();
    assert!(draw(&app, 144, 34).contains("3 verified · 01:12"));
    app.swarm.queue.tasks[0].started_ms = None;
    assert!(!draw(&app, 144, 34).contains("01:12"));
}

#[test]
fn map_uses_short_job_labels_even_on_dense_pages() {
    let (_dir, mut app) = fixture();
    app.swarm.map = Map::Neural;
    app.swarm.queue.tasks = (0..50)
        .map(|_| {
            serde_json::from_str(
                r##"{"id":"x","title":"#13 Phone pairing and setup","state":"running"}"##,
            )
            .unwrap()
        })
        .collect();
    for (w, h) in [(200, 68), (144, 34), (72, 18)] {
        let frame = draw(&app, w, h);
        assert!(frame.matches("Phone pairing").count() >= 2);
    }
    app.swarm.queue.tasks.truncate(1);
    app.swarm.queue.tasks[0].title = None;
    app.swarm.queue.tasks[0].task = "Please review the captions for the demo".into();
    assert!(draw(&app, 120, 36).contains("review captions"));
}

#[test]
fn idle_brain_moves_without_reporting_worker_activity() {
    let mut app = CuttleApp::new("demo", false);
    app.swarm_mode = true;
    let before = draw(&app, 120, 32);
    app.swarm.tick(Duration::from_secs(1));
    let after = draw(&app, 120, 32);
    assert!(before != after);
    assert!(after.contains("STANDBY") && !after.contains("running"));
    assert!(!after.contains("W01"));
}

#[test]
fn mini_stays_within_nine_columns_and_five_rows_on_large_and_small_terminals() {
    let mut app = CuttleApp::new("demo", false);
    app.swarm.map = Map::Neural;
    for (w, h) in [(72, 18), (144, 34), (207, 81)] {
        for _ in 0..8 {
            let dots: Vec<_> = draw(&app, w, h)
                .chars()
                .enumerate()
                .filter(|(_, ch)| ('⠁'..='⣿').contains(ch))
                .map(|(i, _)| (i % w as usize, i / w as usize))
                .collect();
            let span = |values: Vec<usize>| {
                values.iter().max().unwrap() - values.iter().min().unwrap() + 1
            };
            assert_eq!(span(dots.iter().map(|p| p.0).collect()), 9);
            assert_eq!(span(dots.iter().map(|p| p.1).collect()), 5);
            app.swarm.tick(Duration::from_millis(520));
        }
    }
}

#[test]
fn live_links_touch_mini_and_selection_does_not_thicken_them() {
    let (_dir, mut app) = fixture();
    app.swarm.map = Map::Neural;
    let w = 180;
    let links = |app: &CuttleApp| {
        let frame: Vec<_> = draw(app, w, 44).chars().collect();
        let mut columns = Vec::new();
        for dx in 5..45 {
            for x in [w / 2 - dx, w / 2 + dx] {
                let dots: u32 = frame
                    .iter()
                    .skip(x as usize)
                    .step_by(w as usize)
                    .filter(|&ch| ('⠁'..='⣿').contains(ch))
                    .map(|&ch| (ch as u8).count_ones())
                    .sum();
                assert!((1..=3).contains(&dots), "column {x}: {dots} dots");
                columns.push(dots);
            }
        }
        columns
    };
    let before = links(&app);
    key(&mut app, KeyCode::Right);
    assert_eq!(before, links(&app));
}

#[test]
fn communication_uses_queue_and_steering_events_never_tool_activity() {
    let (dir, mut app) = fixture();
    let path = dir.path().join("demo.live.json");
    let mut worker = serde_json::json!({"activity":"read","updated_ms":9000});
    let observe = |app: &mut CuttleApp, worker: &serde_json::Value, now| {
        fs::write(
            &path,
            serde_json::json!({"run":"demo","updated_ms":now,
            "workers":{"x":worker}})
            .to_string(),
        )
        .unwrap();
        app.swarm.refresh(dir.path(), now);
        draw(app, 160, 40)
    };
    let frame = observe(&mut app, &worker, 9000);
    assert!(!frame.contains("Steer") && !frame.contains("Task sent"));
    app.swarm.queue.tasks[0].started_ms = Some(8500);
    assert!(draw(&app, 160, 40).contains("Task sent"));
    worker["steer_requested_ms"] = 10000.into();
    assert!(observe(&mut app, &worker, 10500).contains("Steer requested"));
    key(&mut app, KeyCode::Char('f'));
    worker["steer_delivered_ms"] = 11000.into();
    assert!(observe(&mut app, &worker, 11500).contains("Steer delivered"));
    assert!(!observe(&mut app, &worker, 30000).contains("Steer delivered"));
    app.swarm.queue.tasks[0].state = "review".into();
    app.swarm.queue.tasks[0].ended_ms = Some(30000);
    assert!(draw(&app, 160, 40).contains("Result received"));
    app.swarm.stale = true;
    assert!(!draw(&app, 160, 40).contains("Result received"));
}

#[test]
fn terminal_runs_expire_into_standby_and_history_can_reopen_them() {
    for state in ["failed", "verified", "blocked"] {
        let (dir, mut app) = fixture();
        let path = dir.path().join("demo.json");
        fs::write(&path,format!(r#"{{"pool":"demo","slots":2,"tasks":[{{"id":"a","state":"verified"}},{{"id":"b","title":"Export","state":"{state}"}}]}}"#)).unwrap();
        let now = modified(&path);
        app.swarm.refresh(dir.path(), now);
        let summary = draw(&app, 145, 36);
        assert!(!summary.contains("W02"));
        assert!(summary.contains(&format!("1 {state}")) || state == "verified");
        app.swarm.refresh(dir.path(), now + 9000);
        assert!(draw(&app, 145, 36).contains("STANDBY"));
        key(&mut app, KeyCode::Char('h'));
        app.swarm.refresh(dir.path(), now + 20000);
        assert!(draw(&app, 145, 36).contains("Export"));
        key(&mut app, KeyCode::Char('h'));
        app.swarm.refresh(dir.path(), now + 21000);
        assert!(draw(&app, 145, 36).contains("STANDBY"));
    }
}

#[test]
fn paused_queue_with_no_workers_yields_to_standby_even_with_a_heartbeat() {
    let (dir, mut app) = fixture();
    let path = dir.path().join("demo.json");
    let paused = serde_json::json!({
        "pool": "demo", "slots": 14, "paused": true,
        "tasks": [{"id":"a","state":"verified"},{"id":"b","state":"queued","title":"Audit"}]
    });
    fs::write(&path, paused.to_string()).unwrap();
    let now = modified(&path);
    fs::write(dir.path().join("demo.live.json"), serde_json::json!({
        "run":"demo","brain":"example/coordinator","updated_ms":now
    }).to_string()).unwrap();
    app.swarm.refresh(dir.path(), now);
    let frame = draw(&app, 145, 36);
    assert!(frame.contains("STANDBY") && !frame.contains("W02"));
    key(&mut app, KeyCode::Char('h'));
    app.swarm.refresh(dir.path(), now + 1000);
    assert!(draw(&app, 145, 36).contains("Audit"));
    key(&mut app, KeyCode::Char('h'));
    app.swarm.refresh(dir.path(), now + 2000);
    assert!(draw(&app, 145, 36).contains("STANDBY"));
    assert_eq!(fs::read_to_string(&path).unwrap(), paused.to_string());

    let mut resumed = paused;
    resumed["paused"] = false.into();
    resumed["tasks"][1]["state"] = "running".into();
    fs::write(path, resumed.to_string()).unwrap();
    app.swarm.refresh(dir.path(), now + 3000);
    assert!(draw(&app, 145, 36).contains("W02"));
}

#[test]
fn paused_queue_does_not_mask_another_active_swarm() {
    let (dir, mut app) = fixture();
    let path = dir.path().join("idle.json");
    fs::write(&path, r#"{"pool":"demo","slots":1,"paused":true,"tasks":[{"id":"a","state":"queued"}]}"#).unwrap();
    let now = modified(&path);
    fs::write(dir.path().join("idle.live.json"), serde_json::json!({
        "run":"idle","brain":"example/coordinator","updated_ms":now
    }).to_string()).unwrap();
    app.swarm.refresh(dir.path(), now);
    assert_eq!(app.swarm.run, "demo");
}

#[test]
fn paused_runs_with_workers_and_pending_runs_do_not_expire() {
    let (dir, mut app) = fixture();
    let path = dir.path().join("demo.json");
    for (paused, state) in [
        (true, "running"),
        (true, "launching"),
        (false, "running"),
        (false, "review"),
        (false, "queued"),
    ] {
        fs::write(&path,serde_json::json!({"pool":"demo","slots":1,"paused":paused,"tasks":[{"id":"a","state":state}]}).to_string()).unwrap();
        app.swarm.refresh(dir.path(), modified(&path) + 30000);
        assert!(draw(&app, 145, 36).contains("W01"));
    }
}

#[test]
fn colony_skips_voxel_and_tracks_the_same_workers() {
    let (_dir, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    key(&mut app, KeyCode::Down);
    assert!(draw(&app, 168, 48).contains("BIOLUMINESCENCE"));
    for hotkey in ['v', 'V'] {
        key(&mut app, KeyCode::Char(hotkey));
        let frame = draw(&app, 168, 48);
        assert!(frame.contains("BIOLUMINESCENCE") && !frame.contains("Voxel"));
    }
    key(&mut app, KeyCode::BackTab);
    let frame = draw(&app, 168, 48);
    assert!(frame.contains("CONTROL"));
    assert!(frame.contains("API routing") && frame.contains("CLI tests"));
    key(&mut app, KeyCode::Enter);
    assert!(draw(&app, 168, 48).contains("W02  CLI tests"));
    key(&mut app, KeyCode::Esc);
    for mode in ["BIOLUMINESCENCE", "NEURAL", "CONTROL", "BIOLUMINESCENCE"] {
        key(&mut app, KeyCode::Tab);
        assert!(draw(&app, 168, 48).contains(mode));
        assert_eq!(app.swarm.selected, 1);
    }
    app.swarm.queue.tasks[1].state = "verified".into();
    app.swarm.normalize();
    assert!(!draw(&app, 168, 48).contains("W02"));
    key(&mut app, KeyCode::Char('h'));
    assert!(draw(&app, 168, 48).contains("W02"));
    key(&mut app, KeyCode::Char('h'));
    assert!(draw(&app, 168, 48).contains("BIOLUMINESCENCE"));
}

#[test]
fn projected_map_keeps_one_hundred_labels_and_pages_on_resize() {
    let (_, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    key(&mut app, KeyCode::Char('d'));
    for n in [50, 100] {
        app.swarm.queue.tasks = (0..n)
            .map(|_| serde_json::from_str(r#"{"id":"job","state":"running","title":"Caption review"}"#).unwrap())
            .collect();
        let frame = draw(&app, 208, 80);
        assert!(frame.contains("HALFTONE"));
        for id in 1..=n {
            assert!(frame.contains(&format!("W{id:02} Caption")), "missing {id}");
        }
    }
    for style in ["ASCII", "BIOLUMINESCENCE", "HALFTONE"] {
        key(&mut app, KeyCode::Char('d'));
        let frame = draw(&app, 180, 60);
        assert!(frame.contains(style));
        for id in 1..=100 {
            assert!(frame.contains(&format!("W{id:02} Caption")), "missing {id}");
        }
    }
    app.swarm.selected = 99;
    for (w, h) in [(72, 18), (100, 28), (145, 42), (208, 80)] {
        assert!(draw(&app, w, h).contains("W100"));
    }
}

#[test]
fn halftone_idle_freeze_reduced_motion_and_monochrome() {
    let mut app = CuttleApp::new("test", false);
    app.swarm_mode = true;
    app.depth = ColorDepth::Ansi256;
    key(&mut app, KeyCode::Char('d'));
    let idle = draw(&app, 168, 48);
    assert!(idle.contains("STANDBY") && !idle.contains("W01"));
    app.swarm.tick(Duration::from_secs(1));
    let next = draw(&app, 168, 48);
    assert_ne!(idle, next);
    key(&mut app, KeyCode::Char(' '));
    let frozen = draw(&app, 168, 48);
    app.swarm.tick(Duration::from_secs(1));
    assert_eq!(frozen, draw(&app, 168, 48));
    key(&mut app, KeyCode::Char(' '));
    app.swarm.reduced = true;
    app.swarm.tick(Duration::from_secs(1));
    assert_eq!(next, draw(&app, 168, 48));
    key(&mut app, KeyCode::Tab);
    app.depth = ColorDepth::Mono;
    for mode in ["CONTROL", "NEURAL"] {
        key(&mut app, KeyCode::Tab);
        assert!(draw(&app, 168, 48).contains(mode));
    }
}

#[test]
fn dots_and_ascii_share_live_selection_and_freeze() {
    let (_dir, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    app.swarm.reduced = false;
    key(&mut app, KeyCode::Char('d'));
    let dots = draw(&app, 180, 60);
    assert!(dots.contains("HALFTONE") && dots.contains('⣿') && !dots.contains('▀'));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char('d'));
    let ascii = draw(&app, 180, 60);
    assert!(ascii.contains("ASCII") && ascii.contains('@') && !ascii.contains('⣿'));
    key(&mut app, KeyCode::Char(' '));
    let frozen = draw(&app, 180, 60);
    app.swarm.tick(Duration::from_secs(1));
    assert_eq!(frozen, draw(&app, 180, 60));
    key(&mut app, KeyCode::Enter);
    assert!(draw(&app, 180, 60).contains("W02  CLI tests"));
    key(&mut app, KeyCode::Esc);
    for mode in ["CONTROL", "ASCII"] {
        key(&mut app, KeyCode::Char('h'));
        assert!(draw(&app, 180, 60).contains(mode));
    }
    key(&mut app, KeyCode::Tab);
    assert!(draw(&app, 180, 60).contains("NEURAL"));
}

#[test]
fn halftone_signal_has_one_directional_tip_and_no_idle_tip() {
    let (_dir, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    app.swarm.reduced = false;
    app.swarm.now = 4000;
    key(&mut app, KeyCode::Char('d'));
    let tips = |app: &CuttleApp| {
        draw(app, 180, 60).chars().filter(|c| "▸◂▴▾".contains(*c)).collect::<String>()
    };
    assert_eq!(tips(&app), "");
    app.swarm.queue.tasks[0].started_ms = Some(2200);
    assert_eq!(tips(&app), "▸");
    app.swarm.queue.tasks[0].state = "review".into();
    app.swarm.queue.tasks[0].ended_ms = Some(2200);
    assert_eq!(tips(&app), "◂");
    app.swarm.tick(Duration::from_secs(4));
    assert_eq!(tips(&app), "");
}

#[test]
fn dense_orbits_move_without_losing_worker_labels() {
    let (_dir, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    app.swarm.reduced = false;
    key(&mut app, KeyCode::Char('d'));
    for n in [20, 50, 100] {
        app.swarm.queue.tasks = (0..n).map(|_| Task {
            title: Some("Caption".into()),
            state: "running".into(),
            ..Task::default()
        }).collect();
        let positions = |app: &CuttleApp| {
            let frame = draw(app, 180, 60);
            (1..=n).map(|i| {
                let label = format!("W{i:02} Caption");
                let offset = frame.find(&label).expect("missing label");
                frame[..offset].chars().count()
            }).collect::<Vec<_>>()
        };
        let initial = positions(&app);
        for _ in 0..5 {
            app.swarm.tick(Duration::from_secs(2));
            assert_ne!(initial, positions(&app));
        }
        key(&mut app, KeyCode::Char(' '));
        let frozen = positions(&app);
        app.swarm.tick(Duration::from_secs(3));
        assert_eq!(frozen, positions(&app));
        key(&mut app, KeyCode::Char(' '));
    }
}

#[test]
fn fresh_replacement_keeps_terminal_run_visible_without_editing_history() {
    let (dir, mut app) = fixture();
    let queue = dir.path().join("demo.json");
    let saved = r#"{"pool":"demo","slots":2,"tasks":[{"id":"api","task":"Check API","state":"failed","worker":"old"},{"id":"ui","task":"UI","state":"verified","worker":"done"}]}"#;
    fs::write(&queue, saved).unwrap();
    let now = modified(&queue) + 20_000;
    let file = dir.path().join("demo.replacements.json");
    let report = serde_json::json!({"run":"demo","updated_ms":now,"workers":{
        "new":{"replaces":"old","activity":"Reading","started_ms":now-500},
        "other":{"replaces":"done"},"foreign":{"replaces":"unrelated"}
    }});
    fs::write(&file, report.to_string()).unwrap();
    app.swarm.refresh(dir.path(), now);
    assert_eq!(app.swarm.run, "demo");
    assert_eq!(app.swarm.queue.tasks[0].worker.as_deref(), Some("new"));
    assert_eq!(app.swarm.queue.tasks[1].state, "verified");
    assert_eq!(app.swarm.queue.tasks.iter().filter(|t| t.active()).count(), 1);
    assert_eq!(app.swarm.report(&app.swarm.queue.tasks[0]).unwrap().activity.as_deref(), Some("Reading"));
    assert_eq!(fs::read_to_string(&queue).unwrap(), saved);
    assert!(draw(&app, 160, 50).contains("W01"));
    app.swarm.refresh(dir.path(), now+65_000);
    assert!(app.swarm.queue.tasks.is_empty());
}

#[test]
fn bioluminescence_cycles_and_renders_only_actual_traffic() {
    let (_dir, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    app.swarm.reduced = false;
    app.swarm.now = 4000;
    let idle = draw(&app, 180, 60);
    assert!(idle.contains("BIOLUMINESCENCE"));
    let tips = |app: &CuttleApp| {
        draw(app, 180, 60).chars().filter(|c| "▸◂▴▾".contains(*c)).collect::<String>()
    };
    assert_eq!(tips(&app), "");
    app.swarm.queue.tasks[0].started_ms = Some(2200);
    assert_eq!(tips(&app), "▸");
    app.swarm.queue.tasks[0].state = "review".into();
    app.swarm.queue.tasks[0].ended_ms = Some(2200);
    assert_eq!(tips(&app), "◂");
    key(&mut app, KeyCode::Char(' '));
    let frozen = draw(&app, 180, 60);
    app.swarm.tick(Duration::from_secs(1));
    assert_eq!(frozen, draw(&app, 180, 60));
    key(&mut app, KeyCode::Char(' '));
    app.swarm.reduced = true;
    assert_eq!(tips(&app), "");
    key(&mut app, KeyCode::Char('d'));
    assert!(draw(&app, 180, 60).contains("HALFTONE"));
}

#[test]
fn bioluminescence_keeps_traffic_in_the_footer() {
    let mut app = CuttleApp::new("demo", false);
    app.depth = ColorDepth::TrueColor;
    app.swarm_mode = true;
    app.swarm.map = Map::Bioluminescence;
    let body = |app: &CuttleApp| draw(app, 180, 60).chars().take(55 * 180).collect::<String>();
    let quiet = body(&app);
    app.view.telemetry.cluster_live_tps = 100.;
    assert_eq!(quiet, body(&app));
    assert!(draw(&app, 180, 60).contains("100.0 tok/s"));
}

#[test]
fn bio_finale_requires_a_live_transition_to_all_verified() {
    let (dir, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    let path = dir.path().join("demo.json");
    let update = |state: &str| {
        let q = serde_json::json!({"pool":"demo","slots":1,"tasks":[
            {"id":"api","task":"API","state":state,"started_ms":1000,"worker":"x"}
        ]});
        fs::write(&path, q.to_string()).unwrap();
    };
    app.swarm.reduced = false;
    app.swarm.map = Map::Bioluminescence;
    update("running");
    app.swarm.refresh(dir.path(), 1100);
    assert!(app.swarm.awakening.is_some());
    app.swarm.tick(Duration::from_secs(2));
    update("review");
    app.swarm.refresh(dir.path(), 3100);
    assert!(app.swarm.completion.is_none());
    draw(&app, 160, 52);
    update("verified");
    app.swarm.refresh(dir.path(), 3200);
    let start = app.swarm.completion.unwrap();
    draw(&app, 160, 52);
    app.swarm.tick(Duration::from_secs(2));
    app.swarm.refresh(dir.path(), 5200);
    assert_eq!(app.swarm.completion, Some(start));
    let wave = draw(&app, 160, 52);
    app.swarm.completion = None;
    assert_ne!(wave, draw(&app, 160, 52));
    let mut history = SwarmState::new(false);
    history.refresh(dir.path(), 5200);
    assert!(history.completion.is_none());
    update("failed");
    history.refresh(dir.path(), 5300);
    assert!(history.completion.is_none());
    history.pinned = Some("demo".into());
    update("verified");
    history.refresh(dir.path(), 5400);
    assert!(history.completion.is_none());
}

/// Issue #141: while the controller feed is fresh, its swarm section is the
/// authoritative worker list — the local ledger copy must not mask it.
#[test]
fn controller_payload_preferred_over_local_ledger() {
    let (dir, mut app) = fixture();
    let ctl = serde_json::json!({
        "swarm": {
            "run": "demo",
            "queue": {"pool": "pool/local-worker", "slots": 2, "tasks": [
                {"id": "ctl", "task": "Controller work", "title": "From controller",
                 "state": "running", "worker": "z"}
            ]},
            "live": {"run": "demo", "brain": "demo/Orca", "updated_ms": 1000,
                "workers": {"z": {"model": "demo/Orca", "started_ms": 900}}}
        }
    });
    app.swarm.apply_controller_state(&ctl, 1100);
    app.swarm.refresh(dir.path(), 1100);
    assert_eq!(app.swarm.run, "demo");
    assert!(!app.swarm.stale);
    assert_eq!(app.swarm.queue.tasks.len(), 1);
    let frame = draw(&app, 160, 50);
    assert!(frame.contains("From controller"), "controller task must render");
    assert!(!frame.contains("API routing"), "stale ledger task must not mask the feed");
}

/// Issue #141: once the controller stops reporting, the view falls back to
/// the ledger copy but is visibly marked last-known instead of pretending
/// the copy is current. A fresh poll clears the mark again.
#[test]
fn stale_controller_feed_marks_fallback_stale() {
    let (dir, mut app) = fixture();
    let ctl = serde_json::json!({
        "swarm": {
            "run": "demo",
            "queue": {"pool": "pool/local-worker", "slots": 2, "tasks": [
                {"id": "ctl", "task": "Controller work", "title": "From controller",
                 "state": "running", "worker": "z"}
            ]},
            "live": {"run": "demo", "brain": "demo/Orca", "updated_ms": 1000,
                "workers": {"z": {"model": "demo/Orca", "started_ms": 900}}}
        }
    });
    app.swarm.apply_controller_state(&ctl, 1000);
    app.swarm.refresh(dir.path(), 1000);
    assert!(!app.swarm.stale);
    assert!(draw(&app, 160, 50).contains("From controller"));
    // The controller goes quiet past the freshness window: the ledger copy
    // may have diverged (revived workers, new ids), so mark it last-known.
    app.swarm.refresh(dir.path(), 1000 + CONTROLLER_FRESH_MS + 1);
    assert!(app.swarm.stale, "fallback without a fresh feed must be marked stale");
    let frame = draw(&app, 160, 50);
    assert!(frame.contains("LAST KNOWN"), "divergence must be visible");
    assert!(frame.contains("API routing"), "ledger fallback stays visible");
    // The next controller poll makes the feed authoritative again.
    app.swarm.apply_controller_state(&ctl, 1000 + CONTROLLER_FRESH_MS + 2);
    app.swarm.refresh(dir.path(), 1000 + CONTROLLER_FRESH_MS + 2);
    assert!(!app.swarm.stale);
    assert!(draw(&app, 160, 50).contains("From controller"));
}

/// Issue #141: a controller poll without a swarm section still proves the
/// controller is reachable — the ledger fallback must be marked as possibly
/// diverged rather than silently shown as current.
#[test]
fn controller_without_swarm_section_marks_divergence() {
    let (dir, mut app) = fixture();
    app.swarm.apply_controller_state(&serde_json::json!({"ts": 1.0}), 1000);
    app.swarm.refresh(dir.path(), 1000);
    assert!(app.swarm.stale);
    let frame = draw(&app, 160, 50);
    assert!(frame.contains("LAST KNOWN"));
    assert!(frame.contains("API routing"));
}

#[test]
fn bio_focus_keeps_worker_phases_and_cluster_speed() {
    let (_dir, mut app) = fixture();
    app.depth = ColorDepth::TrueColor;
    app.swarm.map = Map::Bioluminescence;
    app.swarm.focus = true;
    app.swarm.queue.tasks[2].state = "failed".into();
    crate::tui::state::apply_telemetry(&mut app.view, &serde_json::json!({
        "cluster_live_tps": 123.4,
        "active_streams":[
            {"id":1,"model":"shared","worker":"x","phase":"prefill"},
            {"id":2,"model":"shared","worker":"y","phase":"streaming","live_tps":42.5}
        ]
    }));
    for (w, h) in [(160, 48), (96, 30), (72, 26)] {
        for reduced in [false, true] {
            app.swarm.reduced = reduced;
            let view = draw(&app, w, h);
            assert!(view.contains("123.4 tok/s"));
            assert!(view.contains("42.5 tok/s"));
            assert!(view.contains("PREFILL") && view.contains("ERROR"));
        }
    }
    app.swarm.stale = true;
    assert!(!draw(&app, 160, 48).contains("42.5 tok/s"));
}
