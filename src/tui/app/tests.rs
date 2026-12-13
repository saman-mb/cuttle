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
}
