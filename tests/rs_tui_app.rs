use cuttle::tui::app::{AppAction, CuttleApp, DrawerTab, FocusPane};
use cuttle::tui::decisions::DecisionEntry;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::Terminal;
use serde_json::json;
use std::time::Duration;

fn sample_ctl_and_health(omlx_loaded: bool) -> (serde_json::Value, serde_json::Value) {
    let loaded_arr = if omlx_loaded {
        json!([{"id": "GLM-4.7-Flash-4bit", "size_gb": 16.5}])
    } else {
        json!([])
    };
    let ctl = json!({
        "backends": {
            "studio/omlx": {
                "host": "studio",
                "backend": "omlx",
                "models": loaded_arr,
                "used_gb": if omlx_loaded { 16.5 } else { 0.0 },
                "max_gb": 256.0,
                "active_requests": 0,
                "error": null,
                "capabilities": {"load": true, "unload": true, "supervise": false},
            },
            "studio/mtplx": {
                "host": "studio",
                "backend": "mtplx",
                "models": [],
                "error": "connection refused",
                "capabilities": {"load": true, "unload": true, "supervise": true},
            }
        },
        "models": {
            "glm-4.7-flash": {
                "memory_gb": 16.5,
                "placements": [{"host": "studio", "backend": "omlx", "model_id": "GLM-4.7-Flash-4bit", "manual": false}],
            },
            "qwen4-35b": {
                "memory_gb": 34.0,
                "placements": [{"host": "studio", "backend": "omlx", "model_id": "Qwen4-35B", "manual": false}],
            },
            "inkling-2-mini": {
                "memory_gb": 20.0,
                "placements": [{"host": "studio", "backend": "mtplx", "model_id": "inkling", "kind": "supervised", "manual": true}],
            }
        }
    });
    let health = json!({"decisioning": "up"});
    (ctl, health)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn buffer_text(term: &Terminal<TestBackend>) -> String {
    let buf = term.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn models_focused_initially_and_selection_persists_across_polls() {
    let mut app = CuttleApp::new("test-cluster", false);
    assert_eq!(app.focus, FocusPane::Models);

    let (ctl, health) = sample_ctl_and_health(true);
    app.apply_poll(ctl.clone(), health.clone(), vec![]);
    assert_eq!(app.models_state.selected(), Some(0));

    // Move cursor to row 1
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.models_state.selected(), Some(1));
    let selected_key = app.selected_model_key.clone();

    // Poll again (regression test: cursor MUST NOT reset to 0!)
    app.apply_poll(ctl, health, vec![]);
    assert_eq!(app.models_state.selected(), Some(1));
    assert_eq!(app.selected_model_key, selected_key);
}

#[test]
fn tab_cycles_focus_and_transition_only_events() {
    let mut app = CuttleApp::new("test-cluster", false);
    assert_eq!(app.focus, FocusPane::Models);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.focus, FocusPane::Fleet);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.focus, FocusPane::Drawer);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.focus, FocusPane::Models);

    let (ctl1, h) = sample_ctl_and_health(false);
    app.apply_poll(ctl1.clone(), h.clone(), vec![]);
    let count1 = app.events.len();
    assert_eq!(count1, 1); // boot watching event

    // Identical poll -> 0 new events
    app.apply_poll(ctl1, h.clone(), vec![]);
    assert_eq!(app.events.len(), count1);

    // State transition idle -> serving -> 1 new event
    let (ctl2, _) = sample_ctl_and_health(true);
    app.apply_poll(ctl2, h, vec![]);
    assert_eq!(app.events.len(), count1 + 1);
    assert!(app.events.last().unwrap().contains("idle → serving"));
}

#[test]
fn mouse_clicks_rows_tabs_buttons_and_responsive_layout() {
    let mut app = CuttleApp::new("test-cluster", false);
    let (ctl, h) = sample_ctl_and_health(true);
    let decisions = vec![DecisionEntry {
        time_str: "09:15:00".into(),
        tier: "normal".into(),
        model: "qwen4-35b".into(),
        preflight: "ensure".into(),
    }];
    app.apply_poll(ctl, h, decisions);

    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let txt_wide = buffer_text(&term);
    assert!(txt_wide.contains("[1] Inspector"));
    assert!(txt_wide.contains("Fleet (2)"));
    assert!(txt_wide.contains("Models (3)"));

    // Click row 2 of Models table
    let mb = app.layout.models_body;
    let act = app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: mb.x + 2,
        row: mb.y + 3, // y = header, y+1 = row 0, y+2 = row 1, y+3 = row 2
        modifiers: KeyModifiers::NONE,
    });
    assert!(act.is_none());
    assert_eq!(app.focus, FocusPane::Models);
    assert_eq!(app.models_state.selected(), Some(2));

    // Click [2] Decisions tab
    let dec_rect = app
        .layout
        .drawer_tabs
        .iter()
        .find(|(t, _)| *t == DrawerTab::Decisions)
        .unwrap()
        .1;
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: dec_rect.x + 1,
        row: dec_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.drawer_tab, DrawerTab::Decisions);
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    assert!(buffer_text(&term).contains("qwen4-35b"));

    // Switch back to Inspector so action buttons render, then click Sweep
    app.handle_key(key(KeyCode::Char('1')));
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let sweep_rect = app
        .layout
        .action_buttons
        .iter()
        .find(|(a, _)| *a == AppAction::Sweep)
        .unwrap()
        .1;
    let act2 = app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: sweep_rect.x + 1,
        row: sweep_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(act2, Some(AppAction::Sweep));

    // Narrow layout < 100 hides Inspector unless toggled
    let mut narrow_term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    narrow_term
        .draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    assert!(!buffer_text(&narrow_term).contains("[1] Inspector"));
}

#[test]
fn palette_fuzzy_filters_and_runs_sweep_and_ribbon_ticks() {
    let mut app = CuttleApp::new("test-cluster", false);
    let (ctl, h) = sample_ctl_and_health(true);
    app.apply_poll(ctl, h, vec![]);

    app.handle_key(key(KeyCode::Char(':')));
    assert!(app.modal.is_some());
    app.handle_key(key(KeyCode::Char('s')));
    app.handle_key(key(KeyCode::Char('w')));
    let act = app.handle_key(key(KeyCode::Enter));
    assert_eq!(act, Some(AppAction::Sweep));
    assert!(app.modal.is_none());

    let id = app.ribbon.push("sweeping");
    assert!(app.ribbon.is_working());
    app.tick(Duration::from_millis(200));
    assert!(app.ribbon.phase() > 0.0);
    app.ribbon.remove(id);
    assert!(!app.ribbon.is_working());

    // Reduced motion freezes phase
    let mut frozen = CuttleApp::new("test-cluster", true);
    frozen.ribbon.push("loading");
    frozen.tick(Duration::from_millis(200));
    assert_eq!(frozen.ribbon.phase(), 0.0);
}

#[test]
fn fleet_inspector_shows_backend_error_and_probe_works() {
    let mut app = CuttleApp::new("test-cluster", false);
    let ctl = json!({
        "backends": {
            "framework/llama_swap": {
                "host": "framework",
                "backend": "llama_swap",
                "models": [],
                "error": "error sending request for url (http://10.0.0.50:8080/running)",
                "capabilities": {"load": false, "unload": false, "supervise": false},
            },
            "studio/omlx": {
                "host": "studio",
                "backend": "omlx",
                "models": [],
                "error": null,
                "capabilities": {"load": true, "unload": true, "supervise": false},
            }
        },
        "models": {
            "muse-glimmer": {
                "memory_gb": 17.0,
                "placements": [{"host": "framework", "backend": "llama_swap", "model_id": "muse-glimmer", "manual": false}],
            }
        }
    });
    app.apply_poll(ctl, json!({"decisioning": "up"}), vec![]);

    // In Models view on a down backend, Error + Hint surface automatically
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let txt_model = buffer_text(&term);
    assert!(txt_model.contains("Error:"));
    assert!(txt_model.contains("Hint:"));
    assert!(txt_model.contains("[p] Probe"));

    // Tab -> FocusPane::Fleet inspects backend directly and Enter/p trigger Probe
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.focus, FocusPane::Fleet);
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let txt_fleet = buffer_text(&term);
    assert!(txt_fleet.contains("framework/llama_swap"));
    assert!(txt_fleet.contains("Host unreachable"));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Probe));
    assert_eq!(app.handle_key(key(KeyCode::Char('p'))), Some(AppAction::Probe));

    // Palette :probe returns AppAction::Probe
    app.handle_key(key(KeyCode::Char(':')));
    for ch in "probe".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Probe));
}
