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
        // Cloud models have no placements to cross-reference and are skipped;
        // ghost-model stays the only ghost.
        let mut cloud = cluster_yaml();
        cloud["models"]["cloud-model"] = serde_yaml_ng::from_str(
            "cloud: true\ncloud_params:\n  provider: openai\n  api: chat\n",
        )
        .unwrap();
        assert_eq!(ghost_model_names(&cloud, &discovered), vec!["ghost-model".to_string()]);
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
