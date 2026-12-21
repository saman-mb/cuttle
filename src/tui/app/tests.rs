#[cfg(test)]
mod console_tests {
    use super::super::*;
    use crate::agent::NodeEnrollment;

    fn enrollment(url: &str, node: &str) -> NodeEnrollment {
        NodeEnrollment {
            coordinator_url: url.to_string(),
            node_name: node.to_string(),
            agent_token: "test-token".to_string(),
            agent_host: "0.0.0.0".to_string(),
            agent_port: 8100,
            advertise_url: None,
            discovery_method: None,
            joined_at: None,
        }
    }

    #[test]
    fn explicit_coordinator_honors_url_port() {
        let target =
            resolve_console_target_with(Some("http://10.0.0.30:9099"), None, None).unwrap();
        assert_eq!(target.host, "10.0.0.30");
        assert_eq!(target.controller_port, 9099);
        assert_eq!(target.router_port, 4000);
        assert!(target.worker);
        assert!(target.cluster_name.contains("10.0.0.30:9099"));
    }

    #[test]
    fn coordinator_without_port_uses_default() {
        let target = resolve_console_target_with(Some("10.0.0.30"), None, None).unwrap();
        assert_eq!(target.controller_port, 8099);
        assert_eq!(target.host, "10.0.0.30");
    }

    #[test]
    fn enrolled_worker_needs_no_cluster_file() {
        let target = resolve_console_target_with(
            None,
            None,
            Some(enrollment("http://10.0.0.30:8099", "framework")),
        )
        .unwrap();
        assert_eq!(target.host, "10.0.0.30");
        assert_eq!(target.controller_port, 8099);
        assert!(target.worker);
        assert_eq!(target.cluster_name, "worker framework → 10.0.0.30:8099");
        assert!(target.cluster_path.is_none());
    }

    #[test]
    fn local_cluster_is_preserved() {
        let dir = std::env::temp_dir().join(format!("cuttle-console-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cluster = dir.join("cluster.yaml");
        std::fs::write(&cluster, "version: 2\n").unwrap();
        let target = resolve_console_target_with(None, Some(cluster.clone()), None).unwrap();
        assert!(!target.worker);
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.cluster_path, Some(cluster));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_resolvable_is_an_actionable_error() {
        let err = resolve_console_target_with(None, None, None).unwrap_err();
        assert!(err.contains("cuttle join"));
        assert!(err.contains("cuttle up --init"));
    }

    #[test]
    fn parse_endpoint_handles_scheme_path_and_ipv6() {
        assert_eq!(
            parse_coordinator_endpoint("http://host:1234/foo"),
            ("host".to_string(), Some(1234))
        );
        assert_eq!(
            parse_coordinator_endpoint("[::1]:8099"),
            ("[::1]".to_string(), Some(8099))
        );
        assert_eq!(
            parse_coordinator_endpoint("host"),
            ("host".to_string(), None)
        );
    }
}

#[cfg(test)]
mod poll_age_tests {
    use super::super::*;
    use ratatui::backend::TestBackend;

    fn render_text(app: &mut CuttleApp, width: u16, height: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| app.render(f, Duration::from_millis(16))).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn decision_menu_tracks_fallback_and_clicks_the_selected_engine() {
        let mut app = CuttleApp::new("example", true);
        app.apply_poll(json!({}), json!({"decisioning_model":"small","decisioning_last":"heuristic"}), vec![]);
        assert!(render_text(&mut app,100,30).contains("small · last: heuristic"));
        let click = |row| MouseEvent { kind:MouseEventKind::Down(MouseButton::Left),
            column:4,row,modifiers:KeyModifiers::NONE };
        app.engine_menu = Some(vec!["one".into(),"two".into()]);
        render_text(&mut app,100,30);
        assert_eq!(app.handle_mouse(click(3)),Some(AppAction::SetEngine("two".into())));
        assert!(app.engine_menu.is_none());
        app.worker = true;
        assert_eq!(app.handle_mouse(click(1)),None);
        assert!(app.engine_menu.is_none());
    }

    fn sample_backend_ctl(ts: f64) -> Value {
        json!({
            "ts": ts,
            "backends": {
                "studio/omlx": {
                    "host": "studio",
                    "backend": "omlx",
                    "models": [],
                    "used_gb": 0.0,
                    "max_gb": 256.0,
                    "active_requests": 0,
                    "error": null,
                    "capabilities": {"load": true, "unload": true},
                }
            },
            "models": {},
        })
    }

    #[test]
    fn reconnect_dashboard_reports_down_backends_and_clears_after_recovery() {
        let mut app = CuttleApp::new("example", true);
        let mut state = json!({"ts":now_epoch_secs(), "backends": {
            "peer/engine":{"host":"peer", "backend":"engine", "error":"No route to host"},
            "local/idle":{"host":"local", "backend":"idle", "error":"asleep", "capabilities":{"supervise":true}}
        }});
        app.apply_poll(state.clone(), json!({}), vec![]);
        for width in [80, 150] {
            let text = render_text(&mut app, width, 32);
            let header = text.lines().next().unwrap();
            assert!(header.contains("degraded") && header.contains("cuttle doctor"), "{header}");
            assert!(!header.contains("ready"));
        }
        app.metrics_mode = true;
        assert!(render_text(&mut app, 140, 36).contains("DEGRADED"));
        state["backends"]["peer/engine"]["error"] = Value::Null;
        app.apply_poll(state, json!({}), vec![]);
        assert!(render_text(&mut app, 140, 36).contains("READY"));
        app.metrics_mode = false;
        assert!(render_text(&mut app, 150, 32).lines().next().unwrap().contains("ready"));
    }

    #[test]
    fn fresh_snapshot_renders_age_line_without_degraded_marker() {
        let mut app = CuttleApp::new("t", true);
        let now = now_epoch_secs();
        app.apply_poll(sample_backend_ctl(now), json!({}), vec![]);
        assert!(app.poll_error.is_none());
        assert!(!poll_stale(
            app.last_poll_ok_epoch,
            now_epoch_secs(),
            POLL_INTERVAL.as_secs_f64()
        ));
        let text = render_text(&mut app, 120, 30);
        assert!(text.contains("as of"));
        assert!(!text.contains("(stale)"));
        assert!(!text.contains("reconnecting"));
    }

    #[test]
    fn stale_snapshot_renders_degraded_marker_and_age() {
        let mut app = CuttleApp::new("t", true);
        let now = now_epoch_secs();
        app.apply_poll(sample_backend_ctl(now - 90.0), json!({}), vec![]);
        // Backdate the last successful poll: polls stopped landing 90s ago.
        app.last_poll_ok_epoch = Some(now - 90.0);
        let text = render_text(&mut app, 120, 30);
        assert!(text.contains("as of 1m30s"));
        assert!(text.contains("(stale)"));
    }

    #[test]
    fn failed_poll_keeps_last_good_view_and_shows_reconnecting() {
        let mut app = CuttleApp::new("t", true);
        app.apply_poll(
            sample_backend_ctl(now_epoch_secs()),
            json!({"decisioning": "up"}),
            vec![],
        );
        let backends_before = app.view.backends.len();
        assert_eq!(backends_before, 1);

        app.apply_poll(
            json!({"backends": {}, "models": {}, "error": "connection refused"}),
            json!({}),
            vec![],
        );
        assert_eq!(app.poll_error.as_deref(), Some("connection refused"));
        // Last good numbers stay on screen instead of being blanked.
        assert_eq!(app.view.backends.len(), 1);

        let text = render_text(&mut app, 120, 30);
        assert!(text.contains("reconnecting"));
        assert!(!text.contains("(stale)"));
    }

    #[test]
    fn age_helpers_format_seconds_and_minutes() {
        assert_eq!(snapshot_age_label(snapshot_age_secs(97.0, 100.0)), "as of 3s");
        assert_eq!(
            snapshot_age_label(snapshot_age_secs(10.0, 100.0)),
            "as of 1m30s"
        );
        assert_eq!(snapshot_age_secs(200.0, 100.0), 0.0);
        assert!(poll_stale(None, 100.0, 2.0));
        assert!(poll_stale(Some(95.0), 100.0, 2.0));
        assert!(!poll_stale(Some(99.0), 100.0, 2.0));
    }
}

#[cfg(test)]
mod measured_window_tests {
    use super::super::*;

    /// Issue #19: the measured window lookup reads the `/telemetry`
    /// snapshot's `measured` array, matches (model, host, backend) via the
    /// `host/backend` or bare `host` node key, and never yields a zero.
    #[test]
    fn measured_window_for_reads_snapshot_measured_array() {
        let mut app = CuttleApp::new("t", true);
        app.apply_telemetry_json(json!({
            "measured": [
                {"model": "qwen3:14b", "node": "studio/omlx", "samples": [42.0, 48.0],
                 "tps_mean": 45.0, "tps_p50": 45.0, "last_ts": 100.0},
                {"model": "qwen3:14b", "node": "mini/omlx", "samples": [10.0],
                 "tps_mean": 10.0, "tps_p50": 10.0, "last_ts": 90.0},
                {"model": "ghost:7b", "node": "studio/omlx", "samples": [],
                 "tps_mean": 0.0, "tps_p50": 0.0, "last_ts": 0.0},
            ]
        }));
        assert_eq!(
            app.measured_window_for("qwen3:14b", "studio", "omlx"),
            Some((45.0, 2, 100.0))
        );
        assert_eq!(
            app.measured_window_for("qwen3:14b", "mini", "omlx"),
            Some((10.0, 1, 90.0))
        );
        // Unmeasured: unknown model, or an empty sample window.
        assert!(app.measured_window_for("ghost:7b", "studio", "omlx").is_none());
        assert!(app.measured_window_for("unmeasured:7b", "studio", "omlx").is_none());
        // A bare-host node key matches too.
        app.apply_telemetry_json(json!({
            "measured": [
                {"model": "llama", "node": "mini", "samples": [20.0],
                 "tps_mean": 20.0, "tps_p50": 20.0, "last_ts": 80.0},
            ]
        }));
        assert_eq!(
            app.measured_window_for("llama", "mini", "omlx"),
            Some((20.0, 1, 80.0))
        );
    }
}

#[cfg(test)]
mod vitals_hysteresis_tests {
    //! Issue #102: the #97 MissTracker hysteresis is wired into the app and
    //! vitals rendering. One missed sample must not flip a host to offline.
    use super::super::*;
    use crate::tui::vitals::{HostState, MissTracker, DEGRADED_MARK};
    use ratatui::backend::TestBackend;

    fn render_text(app: &mut CuttleApp, width: u16, height: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| app.render(f, Duration::from_millis(16))).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn app_with_threshold(threshold: u32) -> CuttleApp {
        let mut app = CuttleApp::new("t", true);
        app.vitals_misses = MissTracker::with_threshold(threshold);
        app
    }

    /// Controller `/state` payload with one node; `online` is the reported flag.
    fn node_poll(ts: f64, online: bool) -> Value {
        json!({
            "ts": ts,
            "backends": {},
            "models": {},
            "nodes": {
                "studio": {
                    "host": "studio",
                    "online": online,
                    "os": "macOS",
                    "source": "local",
                    "mem_total_gb": 256.0,
                }
            },
        })
    }

    #[test]
    fn single_missed_sample_renders_degraded_not_offline() {
        let mut app = app_with_threshold(3);
        app.apply_poll(node_poll(now_epoch_secs(), true), json!({}), vec![]);
        app.apply_poll(node_poll(now_epoch_secs(), false), json!({}), vec![]);
        assert_eq!(app.vitals_misses.state("studio"), HostState::Degraded);
        let text = render_text(&mut app, 160, 30);
        assert!(text.contains(DEGRADED_MARK), "text: {text}");
        assert!(!text.contains("offline"), "text: {text}");
        // Degraded still counts online in the Machines header.
        assert!(text.contains("Machines (1/1)"), "text: {text}");
    }

    #[test]
    fn threshold_consecutive_misses_flip_host_offline() {
        let mut app = app_with_threshold(3);
        for _ in 0..3 {
            app.apply_poll(node_poll(now_epoch_secs(), false), json!({}), vec![]);
        }
        assert_eq!(app.vitals_misses.state("studio"), HostState::Offline);
        let text = render_text(&mut app, 160, 30);
        assert!(text.contains("offline"), "text: {text}");
        assert!(text.contains("Machines (0/1)"), "text: {text}");
    }

    #[test]
    fn one_good_sample_resets_to_healthy() {
        let mut app = app_with_threshold(3);
        app.apply_poll(node_poll(now_epoch_secs(), false), json!({}), vec![]);
        app.apply_poll(node_poll(now_epoch_secs(), false), json!({}), vec![]);
        assert_eq!(app.vitals_misses.state("studio"), HostState::Degraded);
        app.apply_poll(node_poll(now_epoch_secs(), true), json!({}), vec![]);
        assert_eq!(app.vitals_misses.state("studio"), HostState::Healthy);
        let text = render_text(&mut app, 160, 30);
        assert!(!text.contains(DEGRADED_MARK), "text: {text}");
        assert!(!text.contains("offline"), "text: {text}");
    }

    #[test]
    fn vanished_host_counts_as_missed_sample() {
        let mut app = app_with_threshold(3);
        let mut poll = node_poll(now_epoch_secs(), true);
        // Second host goes missing from the next round's nodes entirely.
        poll["nodes"]["mini"] = json!({"host": "mini", "online": true, "os": "macOS"});
        app.apply_poll(poll, json!({}), vec![]);
        let poll = node_poll(now_epoch_secs(), true);
        app.apply_poll(poll, json!({}), vec![]);
        assert_eq!(app.vitals_misses.misses("mini"), 1);
        assert_eq!(app.vitals_misses.state("mini"), HostState::Degraded);
    }

    #[test]
    fn telemetry_refresh_counts_each_host_once_per_call() {
        let mut app = app_with_threshold(3);
        app.apply_poll(node_poll(now_epoch_secs(), true), json!({}), vec![]);
        // Telemetry-only refresh over the same nodes must not add misses.
        app.apply_telemetry_json(json!({"recent_requests": []}));
        assert_eq!(app.vitals_misses.misses("studio"), 0);
        assert_eq!(app.vitals_misses.state("studio"), HostState::Healthy);
    }
}

#[cfg(test)]
mod fleet_fit_tests {
    use super::super::*;
    use ratatui::backend::TestBackend;

    fn render_text(app: &mut CuttleApp, width: u16, height: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| app.render(f, Duration::from_millis(16))).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Two hosts: studio (240 GB budget) has room for an 8 GB model,
    /// mini (12 GB) does not (8 + 8 headroom = 16 GB needed).
    fn two_host_poll(ts: f64) -> Value {
        json!({
            "ts": ts,
            "backends": {
                "studio/omlx": {
                    "host": "studio", "backend": "omlx", "models": [],
                    "used_gb": 0.0, "max_gb": 240.0,
                    "active_requests": 0, "error": null,
                    "capabilities": {"load": true, "unload": true},
                },
                "mini/ollama": {
                    "host": "mini", "backend": "ollama", "models": [],
                    "used_gb": 0.0, "max_gb": 12.0,
                    "active_requests": 0, "error": null,
                    "capabilities": {"load": true, "unload": true},
                }
            },
            "models": {
                "qwen9-999b-fictional": {
                    "memory_gb": 8.0,
                    "placements": [{"host": "studio", "backend": "omlx"}],
                }
            },
        })
    }

    #[test]
    fn no_fit_lines_clutter_models_panel() {
        let mut app = CuttleApp::new("t", true);
        app.apply_poll(two_host_poll(now_epoch_secs()), json!({}), vec![]);
        let text = render_text(&mut app, 240, 30);
        assert!(!text.contains("fit ▸"), "text: {text}");
    }

    fn make_backend_row(error: Option<&str>, hint: Option<&str>) -> BackendRow {
        BackendRow {
            key: "framework/lmstudio".to_string(),
            host: "framework".to_string(),
            backend: "lmstudio".to_string(),
            state_word: "down".to_string(),
            loaded_gb: 0.0,
            used_gb: None,
            max_gb: None,
            soft_gb: None,
            hard_gb: None,
            pressure: None,
            headroom_gb: None,
            active_requests: 0,
            live_tps: 0.0,
            loaded_models: vec![],
            pid: None,
            error: error.map(ToString::to_string),
            hint: hint.map(ToString::to_string),
        }
    }

    #[test]
    fn diagnose_backend_error_classifies_os_causes_and_respects_hint() {
        let refused = make_backend_row(
            Some("error sending request for url (http://10.0.0.50:1235/api/v0/models): client error (Connect): tcp connect error: Connection refused (os error 61)"),
            None,
        );
        let msg = diagnose_backend_error(&refused);
        assert!(msg.contains("not listening"), "got: {msg}");
        assert!(!msg.contains("Host unreachable"), "got: {msg}");

        let timed_out = make_backend_row(
            Some("error sending request for url (http://10.0.0.50:1235/api/v0/models): operation timed out"),
            None,
        );
        let msg = diagnose_backend_error(&timed_out);
        assert!(msg.contains("timed out"), "got: {msg}");
        assert!(!msg.contains("Host unreachable"), "got: {msg}");

        let unreachable = make_backend_row(
            Some("error sending request for url (http://10.0.0.50:1235/api/v0/models): No route to host (os error 65)"),
            None,
        );
        assert!(diagnose_backend_error(&unreachable).contains("Host unreachable"));

        let eperm = make_backend_row(
            Some("error sending request for url (http://10.0.0.50:1235/api/v0/models): Operation not permitted (os error 1)"),
            None,
        );
        assert!(diagnose_backend_error(&eperm).contains("Local Network"));

        let with_hint = make_backend_row(
            Some("error sending request for url (http://10.0.0.50:1235/api/v0/models)"),
            Some("possible macOS Local Network Privacy block"),
        );
        assert_eq!(
            diagnose_backend_error(&with_hint),
            "possible macOS Local Network Privacy block"
        );
    }

    #[test]
    fn backend_row_parses_hint_from_controller_json() {
        let mut app = CuttleApp::new("t", true);
        let mut poll = two_host_poll(now_epoch_secs());
        poll["backends"]["studio/omlx"]["error"] = json!("error sending request");
        poll["backends"]["studio/omlx"]["hint"] = json!("possible macOS Local Network Privacy block");
        app.apply_poll(poll, json!({}), vec![]);
        let row = app
            .view
            .backends
            .iter()
            .find(|b| b.key == "studio/omlx")
            .expect("studio/omlx row");
        assert_eq!(
            row.hint.as_deref(),
            Some("possible macOS Local Network Privacy block")
        );
    }
}

#[cfg(test)]
mod author_model_audit_tests {
    //! Issue #111: author-screen model removal, placement pruning, and the
    //! ghost-model audit. All mutations go through the pure cluster_edit
    //! functions; the TUI layer only dispatches keys and renders.
    use super::super::*;
    use crate::cluster_edit::{
        ghost_model_names, prune_placement_from_value, remove_model_from_value,
    };
    use crate::tui::author::{AuthorFocus, AuthorState, DiscoveredModel, DiffLineKind};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_yaml_ng::Value as YamlValue;
    use std::collections::HashSet;

    fn cluster_yaml() -> YamlValue {
        serde_yaml_ng::from_str(
            r#"
version: 2
hosts:
  studio:
    os: macOS
    memory_gb: 256.0
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
  mini:
    os: macOS
    memory_gb: 12.0
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
models:
  qwen:
    memory_gb: 8.0
    placements:
      - host: studio
        backend: omlx
        model_id: qwen3:32b
      - host: mini
        backend: omlx
        model_id: qwen3:32b
  ghost-model:
    memory_gb: 4.0
    placements:
      - host: studio
        backend: omlx
        model_id: never-seen:70b
routing:
  tiers:
    fast:
      - qwen
"#,
        )
        .unwrap()
    }

    // ---- cluster_edit pure-function coverage ----

    #[test]
    fn remove_model_from_value_drops_entry_and_routing_refs() {
        let mut raw = cluster_yaml();
        remove_model_from_value(&mut raw, "qwen").unwrap();
        let models = raw.get("models").and_then(|m| m.as_mapping()).unwrap();
        assert!(!models.contains_key(YamlValue::from("qwen")));
        // Other models and placements are untouched.
        assert!(models.contains_key(YamlValue::from("ghost-model")));
        // Tier membership referencing the model is pruned (section removed
        // when its list empties).
        let tiers = raw
            .get("routing")
            .and_then(|r| r.get("tiers"))
            .and_then(|t| t.as_mapping());
        assert!(tiers.is_none_or(|m| !m.contains_key(YamlValue::from("fast"))));
        // Unknown model is a useful error, not a silent no-op.
        let err = remove_model_from_value(&mut raw, "nope").unwrap_err();
        assert!(err.to_string().contains("nope"));
    }

    #[test]
    fn prune_placement_from_value_removes_only_targeted_placement() {
        let mut raw = cluster_yaml();
        prune_placement_from_value(&mut raw, "qwen", "mini", "omlx").unwrap();
        let placements = raw
            .get("models")
            .and_then(|m| m.get("qwen"))
            .and_then(|q| q.get("placements"))
            .and_then(|p| p.as_sequence())
            .unwrap();
        assert_eq!(placements.len(), 1);
        assert_eq!(
            placements[0]
                .get(YamlValue::from("host"))
                .and_then(|v| v.as_str()),
            Some("studio")
        );
        // Model survives with one placement left; routing intact.
        assert!(raw
            .get("models")
            .and_then(|m| m.as_mapping())
            .unwrap()
            .contains_key(YamlValue::from("qwen")));
        // Pruning an untargeted host/backend errors.
        let err = prune_placement_from_value(&mut raw, "qwen", "framework", "ollama").unwrap_err();
        assert!(err.to_string().contains("framework/ollama"));
    }

    #[test]
    fn prune_last_placement_removes_model_and_routing_refs() {
        let mut raw = cluster_yaml();
        prune_placement_from_value(&mut raw, "qwen", "studio", "omlx").unwrap();
        prune_placement_from_value(&mut raw, "qwen", "mini", "omlx").unwrap();
        let models = raw.get("models").and_then(|m| m.as_mapping()).unwrap();
        assert!(!models.contains_key(YamlValue::from("qwen")));
        assert!(raw
            .get("routing")
            .and_then(|r| r.get("tiers"))
            .and_then(|t| t.as_mapping())
            .is_none_or(|m| !m.contains_key(YamlValue::from("fast"))));
    }

    #[test]
    fn ghost_model_names_flags_declared_but_undiscovered_only() {
        let raw = cluster_yaml();
        let discovered: HashSet<String> = ["qwen3:32b".to_string()].into_iter().collect();
        let ghosts = ghost_model_names(&raw, &discovered);
        assert_eq!(ghosts, vec!["ghost-model".to_string()]);
        // With everything discovered, no ghosts remain.
        let all: HashSet<String> = ["qwen3:32b".to_string(), "never-seen:70b".to_string()]
            .into_iter()
            .collect();
        assert!(ghost_model_names(&raw, &all).is_empty());
    }

    // ---- TUI author-screen dispatch ----

    fn author_state(name: &str, selected: Option<&str>, focus: AuthorFocus) -> AuthorState {
        let dir = std::env::temp_dir().join(format!("cuttle-author-111-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("cluster-{name}.yaml"));
        std::fs::write(&path, serde_yaml_ng::to_string(&cluster_yaml()).unwrap()).unwrap();
        AuthorState::open(
            Some(path),
            &crate::tui::state::summarize(&serde_json::json!({}), &serde_json::json!({})),
            selected,
            focus,
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn author_x_removes_active_model_into_pending_edit_and_diff() {
        let mut state = author_state("remove-active", Some("qwen"), AuthorFocus::Discovered);
        state.handle_key(key(KeyCode::Char('x')));
        let models = state.draft_value.get("models").and_then(|m| m.as_mapping());
        assert!(models.is_none_or(|m| !m.contains_key(YamlValue::from("qwen"))));
        assert!(state.has_pending_changes());
        let diff = state.compute_diff();
        assert!(
            diff.iter()
                .any(|l| l.kind == DiffLineKind::Removed && l.text.contains("qwen")),
            "diff must show the removal: {diff:?}"
        );
        // Diff preview confirms before apply, per the existing pipeline.
        state.handle_key(key(KeyCode::Char('p')));
        assert_eq!(state.stage, AuthorStage::DiffPreview);
    }

    #[test]
    fn author_w_prunes_only_selected_placement() {
        let mut state = author_state("prune-placement", Some("qwen"), AuthorFocus::Tiers);
        // Rows: [studio/omlx, mini/omlx]; pick mini then prune.
        state.handle_key(key(KeyCode::Right));
        assert_eq!(state.placement_selected, 1);
        state.handle_key(key(KeyCode::Char('w')));
        let placements = state
            .draft_value
            .get("models")
            .and_then(|m| m.get("qwen"))
            .and_then(|q| q.get("placements"))
            .and_then(|p| p.as_sequence())
            .unwrap();
        assert_eq!(placements.len(), 1);
        assert_eq!(
            placements[0]
                .get(YamlValue::from("host"))
                .and_then(|v| v.as_str()),
            Some("studio")
        );
        assert!(state.has_pending_changes());
    }

    #[test]
    fn author_ghost_pane_flags_and_offers_removal() {
        let mut state = author_state("ghost-pane", None, AuthorFocus::Discovered);
        // Discovery hasn't run yet: nothing is discovered, so every declared
        // model is a ghost candidate. Seed one discovered instance for qwen.
        state.set_discovered(vec![DiscoveredModel {
            host: "studio".to_string(),
            backend: "omlx".to_string(),
            model_id: "qwen3:32b".to_string(),
            suggested_alias: "qwen".to_string(),
            memory_gb: 8.0,
            memory_estimated: false,
            context: None,
            model_file: None,
            loaded: true,
            staged: true,
        }]);
        assert_eq!(state.ghost_models(), vec!["ghost-model".to_string()]);
        state.focus = AuthorFocus::Ghosts;
        state.handle_key(key(KeyCode::Char('x')));
        let models = state.draft_value.get("models").and_then(|m| m.as_mapping());
        assert!(models.is_none_or(|m| !m.contains_key(YamlValue::from("ghost-model"))));
        assert!(state.ghost_models().is_empty());
        assert!(state.has_pending_changes());
        // Esc backs out of the ghost pane instead of closing the modal.
        state.focus = AuthorFocus::Ghosts;
        assert!(state.handle_key(key(KeyCode::Esc)).is_none());
        assert_eq!(state.focus, AuthorFocus::Tiers);
    }
}

#[cfg(test)]
mod author_routing_tests {
    //! Issue #112: author-screen routing pools, decisioning, and tier
    //! priority order (fallback chains). All mutations go through the pure
    //! cluster_edit functions; the TUI layer only dispatches keys and renders.
    use crate::cluster_edit::{
        add_pool_model_from_value, add_tier_model_from_value, create_pool_from_value,
        delete_pool_from_value, move_tier_model_from_value, remove_pool_model_from_value,
        remove_tier_model_from_value, set_decisioning_from_value,
    };
    use crate::tui::author::{
        AuthorFocus, AuthorStage, AuthorState, DiffLineKind, TextInputKind,
    };
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_yaml_ng::Value as YamlValue;

    fn routing_cluster_yaml() -> YamlValue {
        serde_yaml_ng::from_str(
            r#"
version: 2
hosts:
  studio:
    os: macOS
    memory_gb: 256.0
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
models:
  qwen:
    memory_gb: 8.0
    placements:
      - host: studio
        backend: omlx
        model_id: qwen3:32b
  llama:
    memory_gb: 6.0
    placements:
      - host: studio
        backend: omlx
        model_id: llama3:8b
  embedder:
    memory_gb: 1.0
    embedding: true
    placements:
      - host: studio
        backend: omlx
        model_id: nomic-embed
routing:
  tiers:
    fast:
      - qwen
      - llama
"#,
        )
        .unwrap()
    }

    fn pool_models(raw: &YamlValue, pool: &str) -> Vec<String> {
        raw.get("routing")
            .and_then(|r| r.get("pools"))
            .and_then(|p| p.get(pool))
            .and_then(|v| v.get("models"))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    // ---- cluster_edit pure-function coverage: pools ----

    #[test]
    fn create_and_delete_pool_roundtrip() {
        let mut raw = routing_cluster_yaml();
        create_pool_from_value(&mut raw, "local").unwrap();
        assert!(raw
            .get("routing")
            .and_then(|r| r.get("pools"))
            .and_then(|p| p.as_mapping())
            .unwrap()
            .contains_key(YamlValue::from("local")));
        // Duplicate name is an error.
        let err = create_pool_from_value(&mut raw, "local").unwrap_err();
        assert!(err.to_string().contains("already exists"));
        // Whitespace in a pool name is rejected (renders as pool/<name>).
        let err = create_pool_from_value(&mut raw, "my pool").unwrap_err();
        assert!(err.to_string().contains("whitespace"));
        delete_pool_from_value(&mut raw, "local").unwrap();
        assert!(!raw
            .get("routing")
            .and_then(|r| r.get("pools"))
            .and_then(|p| p.as_mapping())
            .unwrap()
            .contains_key(YamlValue::from("local")));
        // Deleting an unknown pool errors.
        let err = delete_pool_from_value(&mut raw, "local").unwrap_err();
        assert!(err.to_string().contains("unknown routing pool"));
    }

    #[test]
    fn pool_membership_add_and_remove() {
        let mut raw = routing_cluster_yaml();
        create_pool_from_value(&mut raw, "local").unwrap();
        add_pool_model_from_value(&mut raw, "local", "qwen").unwrap();
        assert_eq!(pool_models(&raw, "local"), vec!["qwen".to_string()]);
        // Duplicate membership is an error.
        let err = add_pool_model_from_value(&mut raw, "local", "qwen").unwrap_err();
        assert!(err.to_string().contains("already in"));
        // Unknown model and unknown pool are errors.
        assert!(add_pool_model_from_value(&mut raw, "local", "nope")
            .unwrap_err()
            .to_string()
            .contains("not configured"));
        assert!(add_pool_model_from_value(&mut raw, "ghost-pool", "qwen")
            .unwrap_err()
            .to_string()
            .contains("unknown routing pool"));
        // Removing a non-member errors.
        assert!(remove_pool_model_from_value(&mut raw, "local", "llama")
            .unwrap_err()
            .to_string()
            .contains("not in routing pool"));
        // Emptying a pool is refused — the schema requires non-empty pools.
        let err = remove_pool_model_from_value(&mut raw, "local", "qwen").unwrap_err();
        assert!(err.to_string().contains("would be empty"));
        assert_eq!(pool_models(&raw, "local"), vec!["qwen".to_string()]);
    }

    // ---- cluster_edit pure-function coverage: decisioning ----

    #[test]
    fn decisioning_set_validate_and_clear() {
        let mut raw = routing_cluster_yaml();
        assert!(raw
            .as_mapping()
            .unwrap()
            .get("decisioning")
            .is_none());
        set_decisioning_from_value(
            &mut raw,
            Some("qwen"),
            Some("http://127.0.0.1:8000/v1"),
        )
        .unwrap();
        let dec = raw.get("decisioning").and_then(|d| d.as_mapping()).unwrap();
        assert_eq!(
            dec.get(YamlValue::from("model")).and_then(|v| v.as_str()),
            Some("qwen")
        );
        // Invalid base_url schemes / hosts are rejected.
        for bad in ["ftp://x", "not-a-url", "http://", "http://a b"] {
            assert!(
                set_decisioning_from_value(&mut raw, Some("qwen"), Some(bad)).is_err(),
                "expected rejection for {bad}"
            );
        }
        // Undeclared model is rejected; embedding models cannot decide routes.
        assert!(set_decisioning_from_value(&mut raw, Some("nope"), Some("http://x:1/v1"))
            .is_err());
        assert!(
            set_decisioning_from_value(&mut raw, Some("embedder"), Some("http://x:1/v1"))
                .is_err()
        );
        // A set requires a base_url.
        assert!(set_decisioning_from_value(&mut raw, Some("qwen"), None).is_err());
        // Clearing removes the whole block (back to heuristic-only routing).
        set_decisioning_from_value(&mut raw, None, None).unwrap();
        assert!(raw.as_mapping().unwrap().get("decisioning").is_none());
    }

    // ---- cluster_edit pure-function coverage: tier order ----

    #[test]
    fn tier_membership_and_priority_order() {
        let mut raw = routing_cluster_yaml();
        add_tier_model_from_value(&mut raw, "fast", "qwen").unwrap_err();
        // (qwen is already in fast — duplicate is an error.)
        // Unknown tier slot is refused; the author screen does not invent tiers.
        assert!(add_tier_model_from_value(&mut raw, "extreme", "llama").is_err());
        // Undeclared model is refused.
        assert!(add_tier_model_from_value(&mut raw, "fast", "nope").is_err());

        let tier = |raw: &YamlValue| -> Vec<String> {
            raw.get("routing")
                .and_then(|r| r.get("tiers"))
                .and_then(|t| t.get("fast"))
                .and_then(|v| v.as_sequence())
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        };
        assert_eq!(tier(&raw), vec!["qwen".to_string(), "llama".to_string()]);
        // Move llama up: order flips.
        move_tier_model_from_value(&mut raw, "fast", "llama", true).unwrap();
        assert_eq!(tier(&raw), vec!["llama".to_string(), "qwen".to_string()]);
        // Moving past either end is an error, not a silent no-op.
        assert!(move_tier_model_from_value(&mut raw, "fast", "llama", true).is_err());
        assert!(move_tier_model_from_value(&mut raw, "fast", "qwen", false).is_err());
        // Unknown model / tier errors.
        assert!(move_tier_model_from_value(&mut raw, "fast", "nope", true).is_err());
        assert!(move_tier_model_from_value(&mut raw, "nope", "qwen", true).is_err());
        // Removal.
        remove_tier_model_from_value(&mut raw, "fast", "llama").unwrap();
        assert_eq!(tier(&raw), vec!["qwen".to_string()]);
        assert!(remove_tier_model_from_value(&mut raw, "fast", "llama").is_err());
    }

    // ---- TUI author-screen dispatch ----

    fn author_state(name: &str, selected: Option<&str>, focus: AuthorFocus) -> AuthorState {
        let dir = std::env::temp_dir().join(format!("cuttle-author-112-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("cluster-{name}.yaml"));
        std::fs::write(&path, serde_yaml_ng::to_string(&routing_cluster_yaml()).unwrap()).unwrap();
        AuthorState::open(
            Some(path),
            &crate::tui::state::summarize(&serde_json::json!({}), &serde_json::json!({})),
            selected,
            focus,
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(state: &mut AuthorState, text: &str) {
        for c in text.chars() {
            state.handle_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn author_pools_pane_creates_pool_via_text_prompt() {
        let mut state = author_state("pool-create", Some("qwen"), AuthorFocus::Pools);
        state.handle_key(key(KeyCode::Char('n')));
        assert_eq!(
            state.text_input,
            Some((TextInputKind::PoolName, String::new()))
        );
        type_text(&mut state, "local");
        state.handle_key(key(KeyCode::Enter));
        assert!(state.text_input.is_none());
        assert_eq!(
            pool_models(&state.draft_value, "local"),
            Vec::<String>::new()
        );
        assert!(state.has_pending_changes());
        // Esc cancels the prompt without touching the draft.
        state.handle_key(key(KeyCode::Char('n')));
        type_text(&mut state, "junk");
        state.handle_key(key(KeyCode::Esc));
        let pools = state
            .draft_value
            .get("routing")
            .and_then(|r| r.get("pools"))
            .and_then(|p| p.as_mapping());
        assert!(pools.is_none_or(|m| !m.contains_key(YamlValue::from("junk"))));
    }

    #[test]
    fn author_pools_pane_adds_and_deletes_membership() {
        let mut state = author_state("pool-members", Some("qwen"), AuthorFocus::Pools);
        state.handle_key(key(KeyCode::Char('n')));
        type_text(&mut state, "local");
        state.handle_key(key(KeyCode::Enter));
        // Enter on the pool row toggles the active model (qwen) into it.
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            pool_models(&state.draft_value, "local"),
            vec!["qwen".to_string()]
        );
        // [R] removes the selected member row.
        state.handle_key(key(KeyCode::Char('R')));
        // Removing the last member is refused (schema requires non-empty).
        assert_eq!(
            pool_models(&state.draft_value, "local"),
            vec!["qwen".to_string()]
        );
        // [D] deletes the whole pool.
        state.handle_key(key(KeyCode::Char('D')));
        let pools = state
            .draft_value
            .get("routing")
            .and_then(|r| r.get("pools"))
            .and_then(|p| p.as_mapping());
        assert!(pools.is_none_or(|m| !m.contains_key(YamlValue::from("local"))));
        assert!(state.has_pending_changes());
    }

    #[test]
    fn author_decisioning_pane_sets_model_and_validates_base_url() {
        let mut state = author_state("decisioning", Some("qwen"), AuthorFocus::Decisioning);
        // Enter on row 0 sets the decisioning model, base_url from its gateway.
        state.handle_key(key(KeyCode::Enter));
        let (model, base_url) = state.decisioning();
        assert_eq!(model.as_deref(), Some("qwen"));
        assert_eq!(base_url.as_deref(), Some("http://127.0.0.1:8000/v1"));
        // Row 1 + Enter opens the base_url prompt; an invalid URL is refused.
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            state.text_input,
            Some((TextInputKind::DecisioningBaseUrl, "http://127.0.0.1:8000/v1".to_string()))
        );
        type_text(&mut state, "!");
        state.handle_key(key(KeyCode::Enter));
        let (_, base_url) = state.decisioning();
        assert_eq!(base_url.as_deref(), Some("http://127.0.0.1:8000/v1"));
        // [C] clears decisioning entirely (the draft started without it, so
        // clearing after the set round-trip leaves no pending change).
        state.handle_key(key(KeyCode::Char('C')));
        assert_eq!(state.decisioning(), (None, None));
        assert!(!state.has_pending_changes());
    }

    #[test]
    fn author_tiers_pane_reorders_and_removes_members() {
        let mut state = author_state("tier-order", Some("qwen"), AuthorFocus::Tiers);
        let order = |state: &AuthorState| {
            state
                .draft_value
                .get("routing")
                .and_then(|r| r.get("tiers"))
                .and_then(|t| t.get("fast"))
                .and_then(|v| v.as_sequence())
                .map(|seq| {
                    seq.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        assert_eq!(order(&state), vec!["qwen".to_string(), "llama".to_string()]);
        // [m] picks the second member row (llama); [K] moves it up.
        state.handle_key(key(KeyCode::Char('m')));
        assert_eq!(state.tier_member_selected, 1);
        state.handle_key(key(KeyCode::Char('K')));
        assert_eq!(order(&state), vec!["llama".to_string(), "qwen".to_string()]);
        assert!(state.has_pending_changes());
        // [R] removes the selected member row — after the move-up the
        // selection sits on index 1 (qwen).
        state.handle_key(key(KeyCode::Char('R')));
        assert_eq!(order(&state), vec!["llama".to_string()]);
        // Diff preview picks every change up, per the existing pipeline.
        state.handle_key(key(KeyCode::Char('p')));
        assert_eq!(state.stage, AuthorStage::DiffPreview);
        let diff = state.compute_diff();
        assert!(
            diff.iter()
                .any(|l| l.kind == DiffLineKind::Removed && l.text.contains("qwen")),
            "diff must show the tier reorder/removal: {diff:?}"
        );
    }

    #[test]
    fn author_new_panes_back_out_on_esc_and_tab_cycles() {
        let mut state = author_state("pane-nav", Some("qwen"), AuthorFocus::Tiers);
        // Esc from the inspection panes backs out to Tiers, never closes.
        state.focus = AuthorFocus::Pools;
        assert!(state.handle_key(key(KeyCode::Esc)).is_none());
        assert_eq!(state.focus, AuthorFocus::Tiers);
        state.focus = AuthorFocus::Decisioning;
        assert!(state.handle_key(key(KeyCode::Esc)).is_none());
        assert_eq!(state.focus, AuthorFocus::Tiers);
        // Tab reaches every pane (Hosts and the #114 policy editor included)
        // and cycles back.
        state.focus = AuthorFocus::Policy;
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Ghosts);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Pools);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Decisioning);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Hosts);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::PolicyEditor);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Discovered);
    }
}

#[cfg(test)]
mod author_hosts_tests {
    //! Issue #113: author-screen host/backend CRUD with placement guards and
    //! generated node-lifecycle commands. All mutations go through the pure
    //! cluster_edit functions; the TUI layer only dispatches keys and renders.
    use crate::cluster_edit::{
        add_backend_from_value, create_host_from_value, delete_backend_from_value,
        delete_host_from_value, set_backend_field_from_value, set_host_ceiling_from_value,
        set_host_memory_from_value,
    };
    use crate::tui::author::{
        AuthorFocus, AuthorStage, AuthorState, HostsRegion, TextInputKind, BACKEND_FIELDS,
    };
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_yaml_ng::Value as YamlValue;

    fn hosts_cluster_yaml() -> YamlValue {
        serde_yaml_ng::from_str(
            r#"
version: 2
hosts:
  studio:
    os: macos
    memory_gb: 256.0
    ceiling_gb: 240.0
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
        control_url: http://127.0.0.1:8000
      llama_swap:
        gateway_url: http://127.0.0.1:8080/v1
  mini:
    os: macos
    memory_gb: 12.0
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
models:
  qwen:
    memory_gb: 8.0
    placements:
      - host: studio
        backend: omlx
        model_id: qwen3:32b
  llama:
    memory_gb: 6.0
    placements:
      - host: mini
        backend: omlx
        model_id: llama3:8b
routing:
  tiers:
    fast:
      - qwen
"#,
        )
        .unwrap()
    }

    fn hosts_map(raw: &YamlValue) -> &serde_yaml_ng::Mapping {
        raw.get("hosts").and_then(|h| h.as_mapping()).unwrap()
    }

    // ---- cluster_edit pure-function coverage ----

    #[test]
    fn create_host_roundtrip_and_errors() {
        let mut raw = hosts_cluster_yaml();
        create_host_from_value(&mut raw, "framework", "linux", 64.0).unwrap();
        let host = hosts_map(&raw).get(YamlValue::from("framework")).unwrap();
        assert_eq!(
            host.get(YamlValue::from("os")).and_then(|v| v.as_str()),
            Some("linux")
        );
        assert_eq!(
            host.get(YamlValue::from("memory_gb")).and_then(|v| v.as_f64()),
            Some(64.0)
        );
        // Duplicate and empty/whitespace names are refused.
        assert!(create_host_from_value(&mut raw, "framework", "linux", 64.0).is_err());
        assert!(create_host_from_value(&mut raw, "", "linux", 64.0).is_err());
        assert!(create_host_from_value(&mut raw, "my host", "linux", 64.0).is_err());
        // Non-positive memory is refused.
        assert!(create_host_from_value(&mut raw, "mini2", "linux", 0.0).is_err());
        assert!(create_host_from_value(&mut raw, "mini2", "linux", -8.0).is_err());
        // Empty os is refused.
        assert!(create_host_from_value(&mut raw, "mini2", "  ", 8.0).is_err());
    }

    #[test]
    fn delete_host_refused_while_placements_pin_or_select_it() {
        let mut raw = hosts_cluster_yaml();
        // studio is pinned by qwen; mini by llama. Both deletions are refused
        // and the error names the blocking model.
        let err = delete_host_from_value(&mut raw, "studio").unwrap_err();
        assert!(err.to_string().contains("qwen"), "err: {err}");
        let err = delete_host_from_value(&mut raw, "mini").unwrap_err();
        assert!(err.to_string().contains("llama"), "err: {err}");
        // A `select:` placement pins every host it matches.
        raw["models"]["loose"] = serde_yaml_ng::from_str(
            "memory_gb: 2.0\nplacements:\n  - select: {os: macos}\n    backend: omlx\n    model_id: x:1b\n",
        )
        .unwrap();
        let err = delete_host_from_value(&mut raw, "mini").unwrap_err();
        assert!(err.to_string().contains("loose"), "err: {err}");
        // Unknown host errors distinctly.
        assert!(delete_host_from_value(&mut raw, "nope")
            .unwrap_err()
            .to_string()
            .contains("unknown host"));
        // Once placements are gone, deletion succeeds and leaves the tree valid.
        raw["models"].as_mapping_mut().unwrap().remove(YamlValue::from("qwen"));
        raw["models"].as_mapping_mut().unwrap().remove(YamlValue::from("loose"));
        delete_host_from_value(&mut raw, "studio").unwrap();
        assert!(!hosts_map(&raw).contains_key(YamlValue::from("studio")));
    }

    #[test]
    fn host_scalar_edits_validate() {
        let mut raw = hosts_cluster_yaml();
        set_host_memory_from_value(&mut raw, "mini", 32.0).unwrap();
        assert_eq!(
            hosts_map(&raw)
                .get(YamlValue::from("mini"))
                .unwrap()
                .get(YamlValue::from("memory_gb"))
                .and_then(|v| v.as_f64()),
            Some(32.0)
        );
        assert!(set_host_memory_from_value(&mut raw, "mini", 0.0).is_err());
        assert!(set_host_memory_from_value(&mut raw, "nope", 8.0).is_err());
        set_host_ceiling_from_value(&mut raw, "studio", Some(128.0)).unwrap();
        assert_eq!(
            hosts_map(&raw)
                .get(YamlValue::from("studio"))
                .unwrap()
                .get(YamlValue::from("ceiling_gb"))
                .and_then(|v| v.as_f64()),
            Some(128.0)
        );
        // Empty clears the key back to memory-derived.
        set_host_ceiling_from_value(&mut raw, "studio", None).unwrap();
        assert!(hosts_map(&raw)
            .get(YamlValue::from("studio"))
            .unwrap()
            .get(YamlValue::from("ceiling_gb"))
            .is_none());
        assert!(set_host_ceiling_from_value(&mut raw, "studio", Some(-1.0)).is_err());
    }

    #[test]
    fn backend_add_edit_delete_with_guards() {
        let mut raw = hosts_cluster_yaml();
        // Free-form backend names are accepted (schema/doctor fall back to the
        // generic adapter for unknown kinds).
        add_backend_from_value(&mut raw, "mini", "myengine", "http://10.0.0.9:9000").unwrap();
        let entry = hosts_map(&raw)
            .get(YamlValue::from("mini"))
            .unwrap()
            .get(YamlValue::from("backend"))
            .unwrap()
            .get(YamlValue::from("myengine"))
            .unwrap()
            .as_mapping()
            .unwrap()
            .clone();
        assert_eq!(
            entry.get(YamlValue::from("gateway_url")).and_then(|v| v.as_str()),
            Some("http://10.0.0.9:9000/v1")
        );
        assert_eq!(
            entry.get(YamlValue::from("control_url")).and_then(|v| v.as_str()),
            Some("http://10.0.0.9:9000")
        );
        // Duplicate backend, unknown host, empty name, invalid URL all error.
        assert!(add_backend_from_value(&mut raw, "mini", "myengine", "http://x:1").is_err());
        assert!(add_backend_from_value(&mut raw, "nope", "x", "http://x:1").is_err());
        assert!(add_backend_from_value(&mut raw, "mini", "", "http://x:1").is_err());
        assert!(add_backend_from_value(&mut raw, "mini", "ftpengine", "ftp://x:1").is_err());
        assert!(add_backend_from_value(&mut raw, "mini", "badurl", "not a url").is_err());

        // Field edits: urls validate, max_parallel is a positive int, api_key/
        // exclusive_group accept any text; empty clears the optional ones.
        set_backend_field_from_value(&mut raw, "mini", "myengine", "gateway_url", "https://a.b:2/v1").unwrap();
        assert!(set_backend_field_from_value(&mut raw, "mini", "myengine", "gateway_url", "gopher://x").is_err());
        set_backend_field_from_value(&mut raw, "mini", "myengine", "control_url", "https://a.b:2").unwrap();
        set_backend_field_from_value(&mut raw, "mini", "myengine", "api_key", "sk-1").unwrap();
        set_backend_field_from_value(&mut raw, "mini", "myengine", "max_parallel", "4").unwrap();
        set_backend_field_from_value(&mut raw, "mini", "myengine", "exclusive_group", "gpu").unwrap();
        assert!(set_backend_field_from_value(&mut raw, "mini", "myengine", "max_parallel", "0").is_err());
        assert!(set_backend_field_from_value(&mut raw, "mini", "myengine", "max_parallel", "x").is_err());
        assert!(set_backend_field_from_value(&mut raw, "mini", "myengine", "bogus", "v").is_err());
        assert!(set_backend_field_from_value(&mut raw, "nope", "myengine", "api_key", "v").is_err());
        set_backend_field_from_value(&mut raw, "mini", "myengine", "api_key", "").unwrap();
        assert!(hosts_map(&raw)
            .get(YamlValue::from("mini"))
            .unwrap()
            .get(YamlValue::from("backend"))
            .unwrap()
            .get(YamlValue::from("myengine"))
            .unwrap()
            .get(YamlValue::from("api_key"))
            .is_none());

        // Delete refused while a placement references the pair, naming models.
        raw["models"]["pinned"] = serde_yaml_ng::from_str(
            "memory_gb: 1.0\nplacements:\n  - host: mini\n    backend: omlx\n    model_id: y:1b\n",
        )
        .unwrap();
        let err = delete_backend_from_value(&mut raw, "mini", "omlx").unwrap_err();
        assert!(err.to_string().contains("pinned"), "err: {err}");
        delete_backend_from_value(&mut raw, "mini", "myengine").unwrap();
        assert!(!hosts_map(&raw)
            .get(YamlValue::from("mini"))
            .unwrap()
            .get(YamlValue::from("backend"))
            .unwrap()
            .as_mapping()
            .unwrap()
            .contains_key(YamlValue::from("myengine")));
        // Unknown backend / unknown host error.
        assert!(delete_backend_from_value(&mut raw, "mini", "nope").is_err());
        assert!(delete_backend_from_value(&mut raw, "nope", "omlx").is_err());
    }

    // ---- TUI author-screen dispatch ----

    fn author_state(name: &str, focus: AuthorFocus) -> AuthorState {
        let dir = std::env::temp_dir().join(format!("cuttle-author-113-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("cluster-{name}.yaml"));
        std::fs::write(&path, serde_yaml_ng::to_string(&hosts_cluster_yaml()).unwrap()).unwrap();
        AuthorState::open(
            Some(path),
            &crate::tui::state::summarize(&serde_json::json!({}), &serde_json::json!({})),
            None,
            focus,
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(state: &mut AuthorState, text: &str) {
        for c in text.chars() {
            state.handle_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn author_hosts_pane_adds_host_via_prompt_chain() {
        let mut state = author_state("host-add", AuthorFocus::Hosts);
        state.handle_key(key(KeyCode::Char('n')));
        assert_eq!(state.text_input, Some((TextInputKind::HostName, String::new())));
        type_text(&mut state, "framework");
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.text_input, Some((TextInputKind::HostOs, String::new())));
        type_text(&mut state, "linux");
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.text_input, Some((TextInputKind::HostMemoryGb, String::new())));
        type_text(&mut state, "64");
        state.handle_key(key(KeyCode::Enter));
        assert!(state.text_input.is_none());
        assert!(hosts_map(&state.draft_value).contains_key(YamlValue::from("framework")));
        assert!(state.has_pending_changes());
        // Duplicate host via the same chain is refused, tree untouched.
        state.handle_key(key(KeyCode::Char('n')));
        type_text(&mut state, "framework");
        state.handle_key(key(KeyCode::Enter));
        type_text(&mut state, "linux");
        state.handle_key(key(KeyCode::Enter));
        type_text(&mut state, "8");
        state.handle_key(key(KeyCode::Enter));
        assert!(state
            .status_msg
            .as_deref()
            .is_some_and(|m| m.contains("already exists")));
        // Esc cancels a chain mid-way.
        state.handle_key(key(KeyCode::Char('n')));
        type_text(&mut state, "junk");
        state.handle_key(key(KeyCode::Esc));
        assert!(state.text_input.is_none());
        assert!(!hosts_map(&state.draft_value).contains_key(YamlValue::from("junk")));
    }

    #[test]
    fn author_hosts_pane_deletes_host_with_placement_guard() {
        let mut state = author_state("host-del", AuthorFocus::Hosts);
        // studio (row 0) is pinned by qwen — [D] is refused, naming the model.
        state.handle_key(key(KeyCode::Char('D')));
        assert!(state
            .status_msg
            .as_deref()
            .is_some_and(|m| m.contains("qwen")));
        assert!(hosts_map(&state.draft_value).contains_key(YamlValue::from("studio")));
        // After the blocking placement is pruned, deletion goes through.
        state.focus = AuthorFocus::Tiers;
        state.active_model = Some("qwen".to_string());
        state.refresh_derived();
        state.focus = AuthorFocus::Hosts;
        state.handle_key(key(KeyCode::Char('w')));
        // qwen still has mini? no — qwen only had studio; model is now gone.
        state.handle_key(key(KeyCode::Char('D')));
        assert!(!hosts_map(&state.draft_value).contains_key(YamlValue::from("studio")));
        assert!(state.has_pending_changes());
    }

    #[test]
    fn author_hosts_pane_edits_host_scalars() {
        let mut state = author_state("host-edit", AuthorFocus::Hosts);
        // mini is row 1; [↓] selects it, [e] edits memory_gb.
        state.handle_key(key(KeyCode::Down));
        assert_eq!(state.host_selected, 1);
        state.handle_key(key(KeyCode::Char('e')));
        assert!(matches!(state.text_input, Some((TextInputKind::HostMemory, _))));
        // Replace the prefilled value: backspace twice over "12.0" then type.
        for _ in 0..4 {
            state.handle_key(key(KeyCode::Backspace));
        }
        type_text(&mut state, "32");
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            hosts_map(&state.draft_value)
                .get(YamlValue::from("mini"))
                .unwrap()
                .get(YamlValue::from("memory_gb"))
                .and_then(|v| v.as_f64()),
            Some(32.0)
        );
        // [l] edits ceiling_gb; empty clears it.
        state.handle_key(key(KeyCode::Char('l')));
        assert!(matches!(state.text_input, Some((TextInputKind::HostCeiling, _))));
        for _ in 0..6 {
            state.handle_key(key(KeyCode::Backspace));
        }
        state.handle_key(key(KeyCode::Enter));
        assert!(hosts_map(&state.draft_value)
            .get(YamlValue::from("mini"))
            .unwrap()
            .get(YamlValue::from("ceiling_gb"))
            .is_none());
        assert!(state.has_pending_changes());
    }

    #[test]
    fn author_hosts_pane_backend_crud_and_field_edit() {
        let mut state = author_state("backend-crud", AuthorFocus::Hosts);
        // studio (row 0) has omlx + llama_swap; [b] adds via name → URL chain.
        state.handle_key(key(KeyCode::Char('b')));
        assert_eq!(state.text_input, Some((TextInputKind::BackendName, String::new())));
        type_text(&mut state, "vllm");
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.text_input, Some((TextInputKind::BackendUrl, String::new())));
        type_text(&mut state, "http://10.0.0.30:8001");
        state.handle_key(key(KeyCode::Enter));
        assert!(state.host_backend_names().contains(&"vllm".to_string()));
        // Invalid URL in the chain is refused; the tree is untouched.
        state.handle_key(key(KeyCode::Char('b')));
        type_text(&mut state, "badengine");
        state.handle_key(key(KeyCode::Enter));
        type_text(&mut state, "gopher://x");
        state.handle_key(key(KeyCode::Enter));
        assert!(!state.host_backend_names().contains(&"badengine".to_string()));

        // [x] on omlx — pinned by qwen — is refused, naming the model.
        state.handle_key(key(KeyCode::Char('x')));
        assert!(state
            .status_msg
            .as_deref()
            .is_some_and(|m| m.contains("qwen")));
        assert!(state.host_backend_names().contains(&"omlx".to_string()));

        // Enter descends Hosts → Backends; walk to vllm and delete it.
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.hosts_region, HostsRegion::Backends);
        state.handle_key(key(KeyCode::Down)); // llama_swap
        state.handle_key(key(KeyCode::Down)); // vllm
        state.handle_key(key(KeyCode::Char('x')));
        // The add-then-delete nets to zero, so only the removal is asserted.
        assert!(!state.host_backend_names().contains(&"vllm".to_string()));
        assert!(!state.has_pending_changes());

        // ← climbs back to Hosts, ↓ walks to mini, Enter descends twice into
        // the Fields region, ↓ to row 1 (gateway_url), [e] edits it.
        state.handle_key(key(KeyCode::Left));
        assert_eq!(state.hosts_region, HostsRegion::Hosts);
        state.handle_key(key(KeyCode::Down)); // host 1 (mini)
        state.handle_key(key(KeyCode::Enter)); // Backends
        state.handle_key(key(KeyCode::Enter)); // Fields
        assert_eq!(state.hosts_region, HostsRegion::Fields);
        assert_eq!(state.backend_field_selected, 0); // gateway_url row
        state.handle_key(key(KeyCode::Char('e')));
        assert!(matches!(state.text_input, Some((TextInputKind::BackendField, _))));
        assert!(state
            .status_msg
            .as_deref()
            .is_some_and(|m| m.contains("gateway_url")));
        for _ in 0..40 {
            state.handle_key(key(KeyCode::Backspace));
        }
        type_text(&mut state, "ftp://nope");
        state.handle_key(key(KeyCode::Enter));
        // Invalid URL refused: draft still holds the original gateway_url.
        assert!(state
            .status_msg
            .as_deref()
            .is_some_and(|m| m.contains("http(s)")));
        assert_eq!(state.backend_field_value("gateway_url"), "http://127.0.0.1:8000/v1");

        // A valid edit lands in the draft.
        state.handle_key(key(KeyCode::Char('e')));
        for _ in 0..40 {
            state.handle_key(key(KeyCode::Backspace));
        }
        type_text(&mut state, "http://10.0.0.9:8000/v1");
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.backend_field_value("gateway_url"), "http://10.0.0.9:8000/v1");
        assert!(state.has_pending_changes());
    }

    #[test]
    fn author_hosts_pane_generates_node_lifecycle_commands() {
        let mut state = author_state("node-cmds", AuthorFocus::Hosts);
        // [o] generates the probe line for the selected host (studio, row 0).
        state.handle_key(key(KeyCode::Char('o')));
        assert_eq!(
            state.lifecycle_command.as_deref(),
            Some("cuttle node probe studio")
        );
        assert!(state
            .status_msg
            .as_deref()
            .is_some_and(|m| m == "cuttle node probe studio"));
        // [O] generates the remove line; the command is display-only — the
        // draft is untouched (no control-plane call happens in the TUI).
        state.handle_key(key(KeyCode::Char('O')));
        assert_eq!(
            state.lifecycle_command.as_deref(),
            Some("cuttle node remove studio")
        );
        assert!(!state.has_pending_changes());
        assert!(hosts_map(&state.draft_value).contains_key(YamlValue::from("studio")));
        // Switching hosts changes the generated line.
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Char('o')));
        assert_eq!(
            state.lifecycle_command.as_deref(),
            Some("cuttle node probe mini")
        );
        // The generated-command helpers are pure formatting.
        assert_eq!(
            AuthorState::node_lifecycle_command("probe", "framework"),
            "cuttle node probe framework"
        );
        assert_eq!(BACKEND_FIELDS.len(), 5);
    }

    #[test]
    fn author_hosts_pane_reaches_diff_preview_and_esc_backs_out() {
        let mut state = author_state("hosts-nav", AuthorFocus::Tiers);
        // Tab cycles Tiers → Policy → Ghosts → Pools → Decisioning →
        // Hosts → PolicyEditor → Discovered (#114 adds the policy editor).
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Policy);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Ghosts);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Pools);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Decisioning);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Hosts);
        state.handle_key(key(KeyCode::Tab));
        // #114 inserts the policy editor between Hosts and Discovered.
        assert_eq!(state.focus, AuthorFocus::PolicyEditor);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus, AuthorFocus::Discovered);
        // Esc from Hosts backs out to Tiers instead of closing.
        state.focus = AuthorFocus::Hosts;
        assert!(state.handle_key(key(KeyCode::Esc)).is_none());
        assert_eq!(state.focus, AuthorFocus::Tiers);
        // A host edit surfaces in the diff preview.
        state.focus = AuthorFocus::Hosts;
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Char('e')));
        for _ in 0..4 {
            state.handle_key(key(KeyCode::Backspace));
        }
        type_text(&mut state, "24");
        state.handle_key(key(KeyCode::Enter));
        state.handle_key(key(KeyCode::Char('p')));
        assert_eq!(state.stage, AuthorStage::DiffPreview);
        let diff = state.compute_diff();
        assert!(
            diff.iter()
                .any(|l| l.text.contains("memory_gb")),
            "diff must show the host edit: {diff:?}"
        );
    }
}

#[cfg(test)]
mod author_policy_tests {
    //! #114: author-screen policy editor — `routing.policy` scalar knobs,
    //! warm-standby normalization, and `wait_ms` CRUD. Pure cluster_edit
    //! coverage plus TUI-only key dispatch over the PolicyEditor pane.
    use crate::cluster_edit::{
        remove_warm_standby_model_from_value, set_policy_knob_from_value,
        set_warm_standby_minutes_from_value, set_wait_ms_from_value,
        wait_ms_rows, warm_standby_rows, POLICY_KNOBS, WARM_STANDBY_DEFAULT_MINUTES,
    };
    use crate::tui::author::{
        AuthorFocus, AuthorStage, AuthorState, PolicyEditorRegion, TextInputKind,
    };
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_yaml_ng::Value as YamlValue;

    fn policy_cluster_yaml() -> YamlValue {
        serde_yaml_ng::from_str(
            r#"
version: 2
hosts:
  studio:
    os: macOS
    memory_gb: 256.0
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
models:
  qwen:
    memory_gb: 8.0
    placements:
      - host: studio
        backend: omlx
        model_id: qwen3:32b
  llama:
    memory_gb: 6.0
    placements:
      - host: studio
        backend: omlx
        model_id: llama3:8b
  embedder:
    memory_gb: 1.0
    embedding: true
    placements:
      - host: studio
        backend: omlx
        model_id: nomic-embed
routing:
  tiers:
    fast:
      - qwen
      - llama
  policy:
    fail_open: true
    idle_minutes: 15
    warm_standby:
      - qwen
      - llama
    wait_ms:
      qwen: 120
"#,
        )
        .unwrap()
    }

    fn author_state(name: &str) -> AuthorState {
        let dir = std::env::temp_dir().join(format!("cuttle-author-114-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("cluster-{name}.yaml"));
        std::fs::write(&path, serde_yaml_ng::to_string(&policy_cluster_yaml()).unwrap()).unwrap();
        AuthorState::open(
            Some(path),
            &crate::tui::state::summarize(&serde_json::json!({}), &serde_json::json!({})),
            None,
            AuthorFocus::PolicyEditor,
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(state: &mut AuthorState, text: &str) {
        for c in text.chars() {
            state.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn policy_of(raw: &YamlValue) -> Option<serde_yaml_ng::Mapping> {
        raw.get(YamlValue::from("routing"))?
            .get(YamlValue::from("policy"))?
            .as_mapping()
            .cloned()
    }

    // ---- pure cluster_edit coverage (#114) ----

    #[test]
    fn policy_knob_set_remove_and_validation() {
        let mut raw = policy_cluster_yaml();
        // Existing key updates in place.
        set_policy_knob_from_value(&mut raw, "fail_open", "false").unwrap();
        let policy = policy_of(&raw).unwrap();
        assert_eq!(policy.get(YamlValue::from("fail_open")), Some(&YamlValue::Bool(false)));
        // Missing keys are created on set.
        set_policy_knob_from_value(&mut raw, "default_tier", "fast").unwrap();
        set_policy_knob_from_value(&mut raw, "max_host_memory_pct", "85").unwrap();
        set_policy_knob_from_value(&mut raw, "queue_timeout_ms", "250").unwrap();
        set_policy_knob_from_value(&mut raw, "idle_minutes", "5.5").unwrap();
        let policy = policy_of(&raw).unwrap();
        assert_eq!(policy.get(YamlValue::from("default_tier")), Some(&YamlValue::from("fast")));
        assert_eq!(policy.get(YamlValue::from("max_host_memory_pct")), Some(&YamlValue::from(85.0)));
        assert_eq!(policy.get(YamlValue::from("queue_timeout_ms")), Some(&YamlValue::from(250u64)));
        assert_eq!(policy.get(YamlValue::from("idle_minutes")), Some(&YamlValue::from(5.5)));
        // Empty value removes the key (schema default applies again).
        set_policy_knob_from_value(&mut raw, "fail_open", "").unwrap();
        let policy = policy_of(&raw).unwrap();
        assert!(!policy.contains_key(YamlValue::from("fail_open")));
        // Range/type validation rejects bad values and leaves the tree untouched.
        assert!(set_policy_knob_from_value(&mut raw, "max_host_memory_pct", "0").is_err());
        assert!(set_policy_knob_from_value(&mut raw, "max_host_memory_pct", "101").is_err());
        assert!(set_policy_knob_from_value(&mut raw, "default_tier", "turbo").is_err());
        assert!(set_policy_knob_from_value(&mut raw, "queue_timeout_ms", "0").is_err());
        assert!(set_policy_knob_from_value(&mut raw, "idle_minutes", "-1").is_err());
        assert!(set_policy_knob_from_value(&mut raw, "fail_open", "maybe").is_err());
        let err = set_policy_knob_from_value(&mut raw, "nope", "1").unwrap_err();
        assert!(err.to_string().contains("unknown policy knob"), "{err}");
        let policy = policy_of(&raw).unwrap();
        assert_eq!(
            policy.get(YamlValue::from("max_host_memory_pct")),
            Some(&YamlValue::from(85.0)),
            "refused edits must not mutate"
        );
    }

    #[test]
    fn policy_knob_creates_routing_policy_section_on_demand() {
        let mut raw = serde_yaml_ng::from_str("version: 2\nhosts: {}\n").unwrap();
        set_policy_knob_from_value(&mut raw, "fail_open", "on").unwrap();
        let policy = policy_of(&raw).unwrap();
        assert_eq!(policy.get(YamlValue::from("fail_open")), Some(&YamlValue::Bool(true)));
    }

    #[test]
    fn warm_standby_rows_normalize_all_schema_forms() {
        // List form: rows carry no explicit minutes until edited.
        let raw = policy_cluster_yaml();
        let (key, rows) = warm_standby_rows(&raw);
        assert_eq!(key.as_deref(), Some("warm_standby"));
        assert_eq!(rows, vec![("qwen".to_string(), None), ("llama".to_string(), None)]);
        // Mapping form keeps explicit minutes, sorted.
        let mut raw = policy_cluster_yaml();
        set_warm_standby_minutes_from_value(&mut raw, "llama", 45.0).unwrap();
        let (_, rows) = warm_standby_rows(&raw);
        assert_eq!(
            rows,
            vec![
                ("llama".to_string(), Some(45.0)),
                ("qwen".to_string(), Some(WARM_STANDBY_DEFAULT_MINUTES)),
            ]
        );
        // `{models: [...]}` form normalizes too; `standby` spelling is kept.
        let mut raw = policy_cluster_yaml();
        raw["routing"]["policy"]["warm_standby"] = serde_yaml_ng::from_str(
            "models: [qwen, llama]\nqwen: 12\n",
        )
        .unwrap();
        let (key, rows) = warm_standby_rows(&raw);
        assert_eq!(key.as_deref(), Some("warm_standby"));
        assert_eq!(
            rows,
            vec![
                ("llama".to_string(), None),
                ("qwen".to_string(), Some(12.0)),
            ]
        );
    }

    #[test]
    fn warm_standby_set_normalizes_and_validates() {
        let mut raw = policy_cluster_yaml();
        // First edit normalizes list form to `{model: minutes}`, keeping
        // other models at the default window.
        set_warm_standby_minutes_from_value(&mut raw, "qwen", 12.0).unwrap();
        let policy = policy_of(&raw).unwrap();
        let ws = policy.get(YamlValue::from("warm_standby")).unwrap();
        assert_eq!(
            ws.get(YamlValue::from("qwen")),
            Some(&YamlValue::from(12.0))
        );
        assert_eq!(
            ws.get(YamlValue::from("llama")),
            Some(&YamlValue::from(WARM_STANDBY_DEFAULT_MINUTES))
        );
        // Unknown models and non-positive minutes are refused.
        assert!(set_warm_standby_minutes_from_value(&mut raw, "ghost", 5.0).is_err());
        assert!(set_warm_standby_minutes_from_value(&mut raw, "qwen", 0.0).is_err());
        assert!(set_warm_standby_minutes_from_value(&mut raw, "qwen", -3.0).is_err());
    }

    #[test]
    fn warm_standby_remove_drops_key_when_empty() {
        let mut raw = policy_cluster_yaml();
        remove_warm_standby_model_from_value(&mut raw, "qwen").unwrap();
        let policy = policy_of(&raw).unwrap();
        let ws = policy.get(YamlValue::from("warm_standby")).unwrap();
        assert_eq!(ws.as_sequence().unwrap(), &vec![YamlValue::from("llama")]);
        remove_warm_standby_model_from_value(&mut raw, "llama").unwrap();
        let policy = policy_of(&raw).unwrap();
        assert!(
            !policy.contains_key(YamlValue::from("warm_standby")),
            "last entry removed must drop the whole key"
        );
        assert!(remove_warm_standby_model_from_value(&mut raw, "llama").is_err());
    }

    #[test]
    fn wait_ms_set_remove_and_validation() {
        let mut raw = policy_cluster_yaml();
        // Tier and default names plus declared models are accepted.
        set_wait_ms_from_value(&mut raw, "default", "150").unwrap();
        set_wait_ms_from_value(&mut raw, "fast", "75").unwrap();
        let policy = policy_of(&raw).unwrap();
        let wait_ms = policy.get(YamlValue::from("wait_ms")).unwrap();
        assert_eq!(wait_ms.get(YamlValue::from("default")), Some(&YamlValue::from(150u64)));
        assert_eq!(wait_ms.get(YamlValue::from("fast")), Some(&YamlValue::from(75u64)));
        // Unknown names, zero, and non-numbers are refused without mutating.
        assert!(set_wait_ms_from_value(&mut raw, "nope", "10").is_err());
        assert!(set_wait_ms_from_value(&mut raw, "qwen", "0").is_err());
        assert!(set_wait_ms_from_value(&mut raw, "qwen", "soon").is_err());
        let policy = policy_of(&raw).unwrap();
        assert_eq!(
            policy.get(YamlValue::from("wait_ms")).unwrap().get(YamlValue::from("qwen")),
            Some(&YamlValue::from(120u64)),
            "refused edits must not mutate"
        );
        // Empty value removes the entry; emptying the map removes the key.
        set_wait_ms_from_value(&mut raw, "qwen", "").unwrap();
        set_wait_ms_from_value(&mut raw, "default", "").unwrap();
        set_wait_ms_from_value(&mut raw, "fast", "").unwrap();
        let policy = policy_of(&raw).unwrap();
        assert!(!policy.contains_key(YamlValue::from("wait_ms")));
        // Rows sort `default` first, then alphabetically.
        set_wait_ms_from_value(&mut raw, "qwen", "10").unwrap();
        set_wait_ms_from_value(&mut raw, "default", "20").unwrap();
        set_wait_ms_from_value(&mut raw, "fast", "30").unwrap();
        assert_eq!(
            wait_ms_rows(&raw),
            vec![
                ("default".to_string(), 20),
                ("fast".to_string(), 30),
                ("qwen".to_string(), 10),
            ]
        );
    }

    // ---- TUI key dispatch over the PolicyEditor pane (#114) ----

    #[test]
    fn author_policy_editor_knob_edit_applies_and_diffs() {
        let mut state = author_state("knob-edit");
        assert_eq!(state.focus, AuthorFocus::PolicyEditor);
        assert_eq!(state.policy_editor_region, PolicyEditorRegion::Knobs);
        // Row 0 is `default_tier` (absent in the fixture → empty prefill).
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            state.text_input,
            Some((TextInputKind::PolicyKnob, "".to_string()))
        );
        assert_eq!(
            state.prompt_context,
            Some(("default_tier".to_string(), String::new(), String::new()))
        );
        type_text(&mut state, "mid");
        state.handle_key(key(KeyCode::Enter));
        assert!(state.text_input.is_none());
        let policy = policy_of(&state.draft_value).unwrap();
        assert_eq!(policy.get(YamlValue::from("default_tier")), Some(&YamlValue::from("mid")));
        assert!(state.has_pending_changes());
        let diff = state.compute_diff();
        assert!(
            diff.iter().any(|l| l.text.contains("default_tier")),
            "diff must show the knob edit: {diff:?}"
        );
        // Invalid values are refused with a status message, tree untouched.
        state.policy_editor_selected = 1; // max_host_memory_pct
        state.handle_key(key(KeyCode::Enter));
        type_text(&mut state, "500");
        state.handle_key(key(KeyCode::Enter));
        assert!(state.text_input.is_none());
        assert!(state.status_msg.as_deref().unwrap_or("").contains("max_host_memory_pct"));
        let policy = policy_of(&state.draft_value).unwrap();
        assert!(!policy.contains_key(YamlValue::from("max_host_memory_pct")));
    }

    #[test]
    fn author_policy_editor_empty_knob_removes_key_and_shows_diff() {
        let mut state = author_state("knob-remove");
        // Row 5 is `idle_minutes`, preset 15 by the fixture.
        state.policy_editor_selected = 5;
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.text_input, Some((TextInputKind::PolicyKnob, "15".to_string())));
        // Clear the buffer (empty submit removes the key).
        state.text_input.as_mut().unwrap().1.clear();
        state.handle_key(key(KeyCode::Enter));
        let policy = policy_of(&state.draft_value).unwrap();
        assert!(!policy.contains_key(YamlValue::from("idle_minutes")));
        assert!(state.has_pending_changes());
        let diff = state.compute_diff();
        assert!(
            diff.iter().any(|l| l.text.contains("idle_minutes") && l.text.contains('-')),
            "diff must show the removal: {diff:?}"
        );
    }

    #[test]
    fn author_policy_editor_bool_knob_toggles_on_enter() {
        let mut state = author_state("knob-toggle");
        // Row 2 is `direct_local_proxy` (absent → false); Enter toggles it.
        state.policy_editor_selected = 2;
        state.handle_key(key(KeyCode::Enter));
        assert!(state.text_input.is_none(), "bool knobs toggle without a prompt");
        let policy = policy_of(&state.draft_value).unwrap();
        assert_eq!(policy.get(YamlValue::from("direct_local_proxy")), Some(&YamlValue::Bool(true)));
        state.handle_key(key(KeyCode::Enter));
        let policy = policy_of(&state.draft_value).unwrap();
        // Toggling off writes `false` explicitly; the key stays until removed
        // via an empty prompt (bool knobs never open one).
        assert_eq!(
            policy.get(YamlValue::from("direct_local_proxy")),
            Some(&YamlValue::Bool(false))
        );
    }

    #[test]
    fn author_policy_editor_warm_standby_edit_normalizes_to_map() {
        let mut state = author_state("warm-standby");
        // → descends Knobs → WarmStandby.
        state.handle_key(key(KeyCode::Right));
        assert_eq!(state.policy_editor_region, PolicyEditorRegion::WarmStandby);
        // Row 0 is qwen (list form → prompt pre-filled with the default window).
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            state.text_input,
            Some((TextInputKind::WarmStandbyMinutes, WARM_STANDBY_DEFAULT_MINUTES.to_string()))
        );
        state.text_input.as_mut().unwrap().1.clear();
        type_text(&mut state, "12");
        state.handle_key(key(KeyCode::Enter));
        let policy = policy_of(&state.draft_value).unwrap();
        let ws = policy.get(YamlValue::from("warm_standby")).unwrap();
        assert_eq!(ws.get(YamlValue::from("qwen")), Some(&YamlValue::from(12.0)));
        assert_eq!(ws.get(YamlValue::from("llama")), Some(&YamlValue::from(WARM_STANDBY_DEFAULT_MINUTES)));
        // [x] removes the selected row — after normalization rows sort
        // alphabetically, so row 0 is now llama.
        state.handle_key(key(KeyCode::Char('x')));
        let policy = policy_of(&state.draft_value).unwrap();
        let ws = policy.get(YamlValue::from("warm_standby")).unwrap();
        assert_eq!(ws.get(YamlValue::from("llama")), None);
        assert_eq!(ws.get(YamlValue::from("qwen")), Some(&YamlValue::from(12.0)));
        assert!(state.has_pending_changes());
    }

    #[test]
    fn author_policy_editor_wait_ms_create_and_remove() {
        let mut state = author_state("wait-ms");
        // → → descends Knobs → WarmStandby → WaitMs.
        state.handle_key(key(KeyCode::Right));
        state.handle_key(key(KeyCode::Right));
        assert_eq!(state.policy_editor_region, PolicyEditorRegion::WaitMs);
        // [n] opens the two-step name → value chain.
        state.handle_key(key(KeyCode::Char('n')));
        assert_eq!(state.text_input.as_ref().map(|(k, _)| k), Some(&TextInputKind::WaitMsName));
        type_text(&mut state, "ghost");
        state.handle_key(key(KeyCode::Enter));
        assert!(
            state.text_input.is_none(),
            "unknown names are refused at the name step"
        );
        state.handle_key(key(KeyCode::Char('n')));
        type_text(&mut state, "embedder");
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.text_input.as_ref().map(|(k, _)| k), Some(&TextInputKind::WaitMs));
        assert_eq!(
            state.prompt_context,
            Some(("embedder".to_string(), String::new(), String::new()))
        );
        type_text(&mut state, "90");
        state.handle_key(key(KeyCode::Enter));
        let policy = policy_of(&state.draft_value).unwrap();
        let wait_ms = policy.get(YamlValue::from("wait_ms")).unwrap();
        assert_eq!(wait_ms.get(YamlValue::from("embedder")), Some(&YamlValue::from(90u64)));
        // Rows: default first (absent), then alphabetical — embedder, fast?...
        // Fixture has qwen: 120 only, so rows are [embedder, qwen].
        assert_eq!(
            state.wait_ms_editor_rows(),
            vec![("embedder".to_string(), 90), ("qwen".to_string(), 120)]
        );
        // Selecting the embedder row and pressing [x] removes it.
        state.handle_key(key(KeyCode::Char('x')));
        let policy = policy_of(&state.draft_value).unwrap();
        let wait_ms = policy.get(YamlValue::from("wait_ms")).unwrap();
        assert_eq!(wait_ms.get(YamlValue::from("embedder")), None);
        // Esc backs the pane out to Tiers.
        state.focus = AuthorFocus::PolicyEditor;
        assert!(state.handle_key(key(KeyCode::Esc)).is_none());
        assert_eq!(state.focus, AuthorFocus::Tiers);
    }

    #[test]
    fn author_policy_editor_region_navigation_wraps_and_resets() {
        let mut state = author_state("region-nav");
        state.policy_editor_selected = 4;
        // ← from Knobs stays (no wrap, matching the hosts pane).
        state.handle_key(key(KeyCode::Left));
        assert_eq!(state.policy_editor_region, PolicyEditorRegion::Knobs);
        // → descends Knobs → WarmStandby → WaitMs and resets the row cursor.
        state.handle_key(key(KeyCode::Right));
        assert_eq!(state.policy_editor_region, PolicyEditorRegion::WarmStandby);
        assert_eq!(state.policy_editor_selected, 0);
        state.handle_key(key(KeyCode::Right));
        assert_eq!(state.policy_editor_region, PolicyEditorRegion::WaitMs);
        // ← climbs WaitMs → WarmStandby → Knobs.
        state.handle_key(key(KeyCode::Left));
        assert_eq!(state.policy_editor_region, PolicyEditorRegion::WarmStandby);
        state.handle_key(key(KeyCode::Left));
        assert_eq!(state.policy_editor_region, PolicyEditorRegion::Knobs);
        // Row counts track the pending tree.
        assert_eq!(state.policy_editor_rows(), POLICY_KNOBS.len());
        state.policy_editor_region = PolicyEditorRegion::WarmStandby;
        assert_eq!(state.policy_editor_rows(), 2);
        state.policy_editor_region = PolicyEditorRegion::WaitMs;
        assert_eq!(state.policy_editor_rows(), 1);
    }

    #[test]
    fn author_policy_editor_reaches_diff_preview() {
        let mut state = author_state("diff-preview");
        state.policy_editor_selected = 5; // idle_minutes (fixture-preset 15)
        state.handle_key(key(KeyCode::Enter));
        state.text_input.as_mut().unwrap().1.clear();
        type_text(&mut state, "7");
        state.handle_key(key(KeyCode::Enter));
        let policy = policy_of(&state.draft_value).unwrap();
        assert_eq!(policy.get(YamlValue::from("idle_minutes")), Some(&YamlValue::from(7.0)));
        state.handle_key(key(KeyCode::Char('p')));
        assert_eq!(state.stage, AuthorStage::DiffPreview);
        let diff = state.compute_diff();
        assert!(
            diff.iter().any(|l| l.text.contains("idle_minutes")),
            "diff must show the knob edit: {diff:?}"
        );
    }

    #[test]
    fn format_capacity_lines_prints_sorted_pools_and_slots() {
        let cap = serde_json::json!({
            "pools": {
                "local-review": { "hardware_slots": 12, "active_leases": 1 },
                "local-coder": { "hardware_slots": 11, "active_leases": 4 }
            }
        });
        let lines = crate::tui::app::format_capacity_lines(&cap);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "pools:");
        assert!(lines[1].contains("pool/local-coder") && lines[1].contains("hardware_slots=11") && lines[1].contains("active=4"));
        assert!(lines[2].contains("pool/local-review") && lines[2].contains("hardware_slots=12") && lines[2].contains("active=1"));
    }
}
