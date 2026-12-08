use cuttle::tui::app::{
    resolve_gateway_key, run_bench_request, AppAction, CuttleApp, DrawerTab, FocusPane, Modal,
};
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
    assert!(txt_wide.contains("Backends (2)"));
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

#[test]
fn live_telemetry_nodes_vitals_bench_route_and_gateway_actions() {
    let mut app = CuttleApp::new("test-cluster", false);
    let ctl = json!({
        "idle_minutes": 15.0,
        "headroom_gb": 8.0,
        "backends": {
            "studio/omlx": {
                "host": "studio",
                "backend": "omlx",
                "models": [{"id": "Qwen4-35B", "size_gb": 34.0, "idle_seconds": 800.0}],
                "used_gb": 34.0,
                "max_gb": 256.0,
                "soft_gb": 215.0,
                "hard_gb": 232.0,
                "pressure": "ok",
                "active_requests": 1,
                "error": null,
                "capabilities": {"load": true, "unload": true, "supervise": false},
            }
        },
        "models": {
            "qwen4-35b": {
                "memory_gb": 34.0,
                "placements": [
                    {"host": "studio", "backend": "omlx", "model_id": "Qwen4-35B", "manual": false},
                ],
            },
            "glm-4.7-flash": {
                "memory_gb": 16.5,
                "placements": [
                    {"host": "studio", "backend": "omlx", "model_id": "GLM-4.7-Flash-4bit", "manual": false},
                ],
            }
        },
        "nodes": {
            "studio": {
                "host": "studio",
                "os": "macos",
                "chip": "Apple M5 Ultra",
                "online": true,
                "source": "local",
                "cpu_pct": 18.0,
                "cpu_cores": 28,
                "load_1m": 2.45,
                "mem_used_gb": 74.0,
                "mem_total_gb": 256.0,
                "mem_pressure": "ok",
                "gpu_name": "Apple M5 Ultra",
                "gpu_util_pct": 88.0,
                "gpu_mem_used_gb": 36.5,
                "gpu_mem_total_gb": 256.0,
            },
            "framework": {
                "host": "framework",
                "os": "linux",
                "chip": "gfx1151",
                "online": true,
                "source": "ssh",
                "cpu_pct": 12.0,
                "cpu_cores": 32,
                "load_1m": 0.9,
                "mem_used_gb": 24.0,
                "mem_total_gb": 124.0,
                "gpu_util_pct": 0.0,
                "gpu_mem_used_gb": 1.0,
                "gpu_mem_total_gb": 124.0,
                "gpu_temp_c": 31.0,
                "gpu_power_w": 14.2,
            }
        }
    });
    let health = json!({"decisioning": "up"});
    app.apply_poll(ctl.clone(), health.clone(), vec![]);

    let tel = json!({
        "active_count": 1,
        "cluster_live_tps": 168.4,
        "cluster_tps_history": [0, 80, 120, 168],
        "active_streams": [{
            "id": 7,
            "model": "qwen4-35b",
            "node": "studio",
            "tier": "normal",
            "phase": "streaming",
            "elapsed_ms": 420.0,
            "ttft_ms": 185.0,
            "live_tps": 168.4,
            "completion_tokens": 42,
        }],
        "recent_requests": [{
            "id": 6,
            "ts": 1796552000.0,
            "model": "glm-4.7-flash",
            "node": "studio",
            "tier": "trivial",
            "ttft_ms": 95.0,
            "duration_ms": 350.0,
            "tps": 210.5,
            "completion_tokens": 55,
            "cache_hit_pct": 87.5,
            "status": 200,
        }],
        "models": {
            "qwen4-35b": {
                "active_streams": 1,
                "live_tps": 168.4,
                "phase": "streaming",
                "avg_tps": 152.0,
                "max_tps": 189.7,
                "max_tps_node": "studio",
                "ttft_p50_ms": 195.0,
                "ttft_p95_ms": 310.0,
                "cache_hit_pct": 90.2,
                "requests": 14,
                "completion_tokens": 1200,
                "tps_history": [140, 155, 168],
                "nodes": {
                    "studio": {"requests": 12, "avg_tps": 160.1, "max_tps": 189.7, "completion_tokens": 1000},
                    "framework": {"requests": 2, "avg_tps": 72.4, "max_tps": 78.1, "completion_tokens": 200},
                }
            },
            "glm-4.7-flash": {
                "active_streams": 0,
                "avg_tps": 210.5,
                "max_tps": 225.0,
                "max_tps_node": "studio",
                "requests": 5,
                "completion_tokens": 300,
                "tps_history": [205, 210],
                "nodes": {
                    "studio": {"requests": 5, "avg_tps": 210.5, "max_tps": 225.0, "completion_tokens": 300}
                }
            }
        }
    });
    app.apply_telemetry_json(tel);

    // Move to qwen4-35b (index 1, after glm-4.7-flash)
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.selected_model().unwrap().name, "qwen4-35b");

    // Subsequent poll must preserve live telemetry AND selection
    app.apply_poll(ctl, health, vec![]);
    assert_eq!(app.selected_model().unwrap().name, "qwen4-35b");

    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    let wide_insp = buffer_text(&term);
    assert!(wide_insp.contains("168.4"));
    assert!(wide_insp.contains("~211") || wide_insp.contains("~210"));
    assert!(wide_insp.contains("189.7"));
    assert!(wide_insp.contains("framework"));
    assert!(wide_insp.contains("[b] Bench"));
    assert!(wide_insp.contains("Live(1)"));

    // [4] Live tab shows in-flight stream & recent request
    app.handle_key(key(KeyCode::Char('4')));
    assert_eq!(app.drawer_tab, DrawerTab::Live);
    term.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    let live_txt = buffer_text(&term);
    assert!(live_txt.contains("qwen4-35b@studio"));
    assert!(live_txt.contains("glm-4.7-flash@studio"));

    // [5] Nodes tab shows cluster & per-node vitals
    app.handle_key(key(KeyCode::Char('5')));
    assert_eq!(app.drawer_tab, DrawerTab::Nodes);
    term.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    let nodes_txt = buffer_text(&term);
    assert!(nodes_txt.contains("2/2 nodes online"));
    assert!(nodes_txt.contains("Apple M5 Ultra"));
    assert!(nodes_txt.contains("gfx1151"));
    assert!(nodes_txt.contains("14.2W"));

    // Narrow 80x24 still renders cleanly without panicking
    let mut narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
    narrow.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    assert!(buffer_text(&narrow).contains("TOK/S"));

    // Key 'b' dispatches Bench(selected_model)
    assert_eq!(
        app.handle_key(key(KeyCode::Char('b'))),
        Some(AppAction::Bench("qwen4-35b".into()))
    );

    // Key 't' opens RouteTest modal, typing + Enter dispatches AppAction::RouteTest
    app.handle_key(key(KeyCode::Char('t')));
    for ch in "design a cache".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RouteTest("design a cache".into()))
    );
    app.handle_key(key(KeyCode::Esc));

    // Palette :gateway returns AppAction::OpenGateway
    app.handle_key(key(KeyCode::Char(':')));
    for ch in "gateway".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::OpenGateway)
    );
}

#[test]
fn hardening_scroll_reset_ctrl_u_cloud_guard_and_key_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let cluster = tmp.path().join("cluster.yaml");
    std::fs::write(
        &cluster,
        "version: 2\ngateway:\n  port: 4000\n  master_key: sk-yaml-test\nhosts: {}\nmodels: {}\n",
    )
    .unwrap();
    // Temporarily unset env vars only if not set globally, or test file reading via explicit cluster
    if std::env::var_os("CUTTLE_MASTER_KEY").is_none()
        && std::env::var_os("LITELLM_MASTER_KEY").is_none()
    {
        assert_eq!(
            resolve_gateway_key(Some(&cluster)).as_deref(),
            Some("sk-yaml-test")
        );
        let cluster_no_key = tmp.path().join("cluster2.yaml");
        std::fs::write(&cluster_no_key, "version: 2\nname: x\nhosts: {}\nmodels: {}\n").unwrap();
        std::fs::write(tmp.path().join(".env"), "LITELLM_MASTER_KEY=sk-env-file\n").unwrap();
        assert_eq!(
            resolve_gateway_key(Some(&cluster_no_key)).as_deref(),
            Some("sk-env-file")
        );
    }

    let mut app = CuttleApp::new("test-cluster", false);
    let ctl = json!({
        "backends": {
            "studio/omlx": {
                "host": "studio", "backend": "omlx", "models": [], "error": null,
                "capabilities": {"load": true, "unload": true, "supervise": false},
            }
        },
        "models": {
            "cloud-x": {"cloud": true, "placements": []},
            "local-m": {"memory_gb": 16.0, "placements": [{"host": "studio", "backend": "omlx", "model_id": "m", "manual": false}]},
        }
    });
    app.apply_poll(ctl, json!({"decisioning": "up"}), vec![]);

    // Cloud model is index 0: l/u/Enter are guarded and Inspector omits Load/Unload
    assert_eq!(app.selected_model().unwrap().name, "cloud-x");
    assert!(app.handle_key(key(KeyCode::Char('l'))).is_none());
    assert!(app.handle_key(key(KeyCode::Char('u'))).is_none());
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());

    let mut term = Terminal::new(TestBackend::new(120, 34)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    let cloud_txt = buffer_text(&term);
    assert!(!cloud_txt.contains("[l] Load"));
    assert!(cloud_txt.contains("[b] Bench"));

    // Scroll reset on drawer tab switch
    app.drawer_scroll = 9;
    app.handle_key(key(KeyCode::Char('4')));
    assert_eq!(app.drawer_scroll, 0);

    // Ctrl+A ignored, Ctrl+U clears RouteTest & Palette
    app.handle_key(key(KeyCode::Char('t')));
    app.handle_key(key(KeyCode::Char('a')));
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('b')));
    if let Some(Modal::RouteTest { ref query, .. }) = app.modal {
        assert_eq!(query, "ab");
    } else {
        panic!("expected RouteTest modal");
    }
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    if let Some(Modal::RouteTest { ref query, .. }) = app.modal {
        assert_eq!(query, "");
    }
    app.handle_key(key(KeyCode::Esc));

    // Events render newest first and respect scroll
    for i in 1..=6 {
        app.push_event(format!("evt-{i}"));
    }
    app.handle_key(key(KeyCode::Char('3')));
    term.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    let ev_txt = buffer_text(&term);
    let pos_6 = ev_txt.find("evt-6").unwrap();
    let pos_1 = ev_txt.find("evt-1").unwrap();
    assert!(pos_6 < pos_1, "events must render newest first");
}

#[tokio::test]
async fn bench_request_sends_bearer_token_to_auth_enforcing_router() {
    use axum::{
        body::Body,
        http::{header, HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Router,
    };
    use futures_util::stream;
    use std::convert::Infallible;
    use tokio::net::TcpListener;

    let app = Router::new().route(
        "/v1/chat/completions",
        post(|headers: HeaderMap| async move {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth != "Bearer sk-secret-bench" {
                return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
            }
            let chunks = vec![
                Ok::<_, Infallible>(axum::body::Bytes::from_static(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"one two three four\"}}]}\n\n",
                )),
                Ok::<_, Infallible>(axum::body::Bytes::from_static(
                    b"data: {\"choices\":[],\"usage\":{\"completion_tokens\":24}}\n\ndata: [DONE]\n\n",
                )),
            ];
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream::iter(chunks)),
            )
                .into_response()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    // Without key -> 401
    let fail = run_bench_request(&client, "127.0.0.1", 0, port, None, "glm-4.7-flash").await;
    assert!(!fail.ok);
    assert!(fail.error.unwrap().contains("401"));

    // With Bearer key -> 200 OK with exact 24 tokens
    let ok = run_bench_request(&client, "127.0.0.1", 0, port, Some("sk-secret-bench"), "glm-4.7-flash").await;
    assert!(ok.ok, "expected ok, got {:?}", ok.error);
    assert_eq!(ok.tokens, 24);
    assert!(ok.ttft_ms.is_some());
}

#[test]
fn wide_layout_fills_space_with_dense_columns_cluster_vitals_and_live_traffic() {
    let mut app = CuttleApp::new("test-cluster", false);
    let ctl = json!({
        "backends": {
            "studio/omlx": {
                "host": "studio", "backend": "omlx",
                "models": [{"id": "Qwen4", "size_gb": 34.0, "idle_seconds": 600.0}],
                "used_gb": 34.0, "max_gb": 256.0, "error": null,
                "capabilities": {"load": true, "unload": true, "supervise": false},
            }
        },
        "models": {
            "qwen4-35b": {
                "memory_gb": 34.0,
                "placements": [{"host": "studio", "backend": "omlx", "model_id": "Qwen4", "manual": false}],
            }
        },
        "nodes": {
            "studio": {
                "host": "studio", "os": "macos", "chip": "Apple M5 Ultra", "online": true,
                "source": "local", "cpu_pct": 12.0, "cpu_cores": 30, "mem_used_gb": 80.0,
                "mem_total_gb": 256.0, "gpu_util_pct": 40.0, "gpu_mem_used_gb": 40.0, "gpu_mem_total_gb": 256.0
            },
            "framework": {
                "host": "framework", "os": "linux", "chip": "gfx1151", "online": true,
                "source": "ssh", "cpu_pct": 4.0, "cpu_cores": 32, "mem_used_gb": 10.0,
                "mem_total_gb": 124.0, "gpu_util_pct": 0.0, "gpu_mem_used_gb": 1.0,
                "gpu_mem_total_gb": 124.0, "gpu_temp_c": 29.0, "gpu_power_w": 15.0
            }
        }
    });
    app.apply_poll(ctl, json!({"decisioning": "up"}), vec![]);
    app.apply_telemetry_json(json!({
        "active_count": 1,
        "cluster_live_tps": 170.0,
        "cluster_tps_history": [0, 80, 170],
        "active_streams": [{"id": 1, "model": "qwen4-35b", "node": "studio", "phase": "streaming", "live_tps": 170.0, "completion_tokens": 30}],
        "recent_requests": [{"id": 0, "ts": 1796552000.0, "model": "qwen4-35b", "node": "studio", "tps": 165.0, "completion_tokens": 48, "cache_hit_pct": 91.0, "status": 200}],
        "models": {"qwen4-35b": {"active_streams": 1, "live_tps": 170.0, "phase": "streaming", "avg_tps": 165.0, "max_tps": 195.0, "max_tps_node": "studio", "cache_hit_pct": 91.0}}
    }));

    let mut term = Terminal::new(TestBackend::new(168, 42)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    let txt = buffer_text(&term);
    assert!(txt.contains("NODE"));
    assert!(txt.contains("PEAK"));
    assert!(txt.contains("KV%"));
    assert!(txt.contains("IDLE"));
    assert!(txt.contains("Machines (2/2) · Cluster"));
    assert!(txt.contains("Live Traffic"));
    assert!(txt.contains("↑195"));
    assert!(txt.contains("91%"));
}

#[test]
fn metrics_cockpit_toggle_spotlight_and_responsive_layouts() {
    let mut app = CuttleApp::new("test-cluster", true);
    let ctl = json!({
        "backends": {
            "studio/omlx": {
                "host": "studio", "backend": "omlx",
                "models": [{"id": "Qwen4", "size_gb": 34.0, "idle_seconds": 5.0}],
                "used_gb": 34.0, "max_gb": 256.0, "error": null,
                "capabilities": {"load": true, "unload": true, "supervise": false},
            }
        },
        "models": {
            "qwen4-35b": {
                "memory_gb": 34.0,
                "placements": [{"host": "studio", "backend": "omlx", "model_id": "Qwen4", "manual": false}],
            },
            "cloud-x": {"memory_gb": null, "placements": []}
        },
        "nodes": {
            "studio": {
                "host": "studio", "os": "macos", "chip": "Apple M5 Ultra", "online": true,
                "source": "local", "cpu_pct": 12.0, "mem_used_gb": 80.0, "mem_total_gb": 256.0,
                "gpu_util_pct": 40.0, "gpu_mem_used_gb": 40.0, "gpu_mem_total_gb": 256.0
            },
            "framework": {
                "host": "framework", "os": "linux", "chip": "gfx1151", "online": true,
                "source": "ssh", "cpu_pct": 4.0, "mem_used_gb": 10.0, "mem_total_gb": 124.0,
                "gpu_util_pct": 0.0, "gpu_mem_used_gb": 1.0, "gpu_mem_total_gb": 124.0,
                "gpu_temp_c": 29.0, "gpu_power_w": 15.0
            }
        }
    });
    app.apply_poll(ctl, json!({"decisioning": "up"}), vec![]);
    let mut hist5 = vec![0u64; 150];
    hist5[140] = 120;
    hist5[149] = 175;
    app.apply_telemetry_json(json!({
        "active_count": 1,
        "cluster_live_tps": 175.4,
        "cluster_tps_history": [0, 120, 175],
        "cluster_tps_history_5m": hist5,
        "cluster_5m_min_tps": 120.0,
        "cluster_5m_max_tps": 175.0,
        "cluster_avg_prefill_tps": 1100.0,
        "total_tokens_served": 48200,
        "active_streams": [{"id": 1, "model": "qwen4-35b", "node": "studio", "phase": "streaming",
            "live_tps": 175.4, "ttft_ms": 92.0, "completion_tokens": 30, "prompt_tokens": 100, "cached_tokens": 84}],
        "recent_requests": [],
        "models": {"qwen4-35b": {"active_streams": 1, "live_tps": 175.4, "phase": "streaming",
            "avg_tps": 169.2, "max_tps": 184.6, "max_tps_node": "studio", "requests": 12,
            "tps_history": [160, 170, 184]}}
    }));

    // m toggles in, Esc out, m back in
    assert!(!app.metrics_mode);
    app.handle_key(key(KeyCode::Char('m')));
    assert!(app.metrics_mode);
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.metrics_mode);
    app.handle_key(key(KeyCode::Char('m')));
    assert!(app.metrics_mode);

    // reduced motion snaps the needle to the live value
    app.tick(Duration::from_millis(33));
    assert!((app.metrics_display_tps - 175.4).abs() < 0.01);

    // spotlight cycles cluster -> qwen4-35b (cloud excluded) -> cluster
    assert_eq!(cuttle::tui::metrics::target_count(&app), 2);
    app.handle_key(key(KeyCode::Char(']')));
    assert_eq!(app.metrics_target_idx, 1);
    assert_eq!(
        app.handle_key(key(KeyCode::Char('b'))),
        Some(cuttle::tui::app::AppAction::Bench("qwen4-35b".into()))
    );
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.metrics_target_idx, 0);
    // Navigation keys in cockpit don't leak to the dashboard (l does nothing)
    assert_eq!(app.handle_key(key(KeyCode::Char('l'))), None);

    // Wide fullscreen
    let mut wide = Terminal::new(TestBackend::new(168, 42)).unwrap();
    wide.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    let txt = buffer_text(&wide);
    assert!(txt.contains("STREAMING"), "{txt}");
    assert!(txt.contains("THROUGHPUT"));
    assert!(txt.contains("TTFT · PREFILL"));
    assert!(txt.contains("92 ms"));
    assert!(txt.contains("KV hit 84%"));
    assert!(txt.contains("LAST 5 MIN"));
    assert!(txt.contains("48.2K tok served"));
    assert!(txt.contains("studio"));
    assert!(txt.contains("framework"));
    assert!(txt.contains("█"), "big digits rendered");

    // Split-pane and ultra-compact must render without panics and keep key info.
    // Taller split panes fill the leftover rows with a compact recent feed and
    // keep the 5-minute waveform; ultra-compact panes stay on the core readout.
    for (w, h) in [(120u16, 34u16), (68, 38), (56, 28), (52, 22), (40, 12)] {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
        let s = buffer_text(&t);
        assert!(s.contains("175.4") || s.contains("█"), "{w}x{h}: {s}");
        if h >= 20 {
            assert!(s.contains("STREAMS · KV"), "{w}x{h}: {s}");
            assert!(s.contains("studio"), "{w}x{h}: {s}");
        }
        if w == 120 {
            assert!(s.contains("RANGE"), "120x34: {s}");
            assert!(s.contains("peak qwen4-35b @ studio"), "120x34: {s}");
        }
        if h >= 28 {
            assert!(s.contains("DECODE TOK/S"), "{w}x{h}: {s}");
        }
        if h >= 34 {
            assert!(s.contains("RECENT"), "{w}x{h}: {s}");
        }
    }

    // Model spotlight renders its own history
    app.metrics_target_idx = 1;
    wide.draw(|f| app.render(f, Duration::from_millis(33))).unwrap();
    let txt2 = buffer_text(&wide);
    assert!(txt2.contains("QWEN4-35B"));
    assert!(txt2.contains("LAST 3 RUNS"));
}

#[test]
fn big_digit_font_and_dial_ceiling() {
    let rows = cuttle::tui::metrics::big_digits("10.5");
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.chars().count() == rows[0].chars().count()));
    assert_eq!(cuttle::tui::metrics::dial_ceiling(43.0, 0.0), 100.0);
    assert_eq!(cuttle::tui::metrics::dial_ceiling(175.0, 184.6), 300.0);
    assert_eq!(cuttle::tui::metrics::dial_ceiling(0.0, 0.0), 100.0);
    assert_eq!(cuttle::tui::metrics::history_title(0), "TOK/S · NO RUNS YET");
    assert_eq!(cuttle::tui::metrics::history_title(1), "TOK/S · LAST RUN");
    assert_eq!(cuttle::tui::metrics::history_title(2), "TOK/S · LAST 2 RUNS");
}
