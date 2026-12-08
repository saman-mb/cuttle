use cuttle::tui::chromatophore::ChromatophoreRibbon;
use cuttle::tui::palette::{fuzzy, COMMANDS};
use cuttle::tui::state::summarize;
use cuttle::tui::theme::{detect_depth, resolve_color, state_glyph, ColorDepth, Token};
use ratatui::style::Color;
use serde_json::json;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn theme_tokens_and_depth_degradation() {
    assert_eq!(
        resolve_color(Token::Biolume, ColorDepth::TrueColor),
        Some(Color::Rgb(0x17, 0x9E, 0xD1))
    );
    assert!(matches!(
        resolve_color(Token::Biolume, ColorDepth::Ansi256),
        Some(Color::Indexed(_))
    ));
    assert_eq!(resolve_color(Token::Biolume, ColorDepth::Mono), None);
    assert_eq!(state_glyph("serving"), "●");
    assert_eq!(state_glyph("on demand"), "◐");
    assert_eq!(state_glyph("down"), "✕");

    let _g = ENV_LOCK.lock().unwrap();
    let prev = std::env::var_os("NO_COLOR");
    std::env::set_var("NO_COLOR", "1");
    assert_eq!(detect_depth(), ColorDepth::Mono);
    match prev {
        Some(v) => std::env::set_var("NO_COLOR", v),
        None => std::env::remove_var("NO_COLOR"),
    }
}

#[test]
fn chromatophore_ribbon_idle_cycling_and_reduced_motion() {
    let mut ribbon = ChromatophoreRibbon::new(false);
    assert!(!ribbon.is_working());
    let idle: String = ribbon
        .render_spans(ColorDepth::TrueColor)
        .into_iter()
        .map(|s| s.content.into_owned())
        .collect();
    assert!(idle.contains("ready"));

    let id = ribbon.push("loading qwen4-35b");
    assert!(ribbon.is_working());
    let frame0 = ribbon.render_spans(ColorDepth::TrueColor);
    let fg0: Vec<Option<Color>> = frame0.iter().take(8).map(|s| s.style.fg).collect();
    assert!(fg0.iter().any(|c| *c != fg0[0])); // distinct colors across cells

    ribbon.tick(0.25);
    let frame1 = ribbon.render_spans(ColorDepth::TrueColor);
    let fg1: Vec<Option<Color>> = frame1.iter().take(8).map(|s| s.style.fg).collect();
    assert_ne!(fg0, fg1); // colors smoothly cycle on tick

    ribbon.remove(id);
    assert!(!ribbon.is_working());

    // Reduced motion freezes phase and skips wave animation
    let mut frozen = ChromatophoreRibbon::new(true);
    frozen.push("sweeping");
    let p0 = frozen.phase();
    frozen.tick(0.5);
    assert_eq!(frozen.phase(), p0);
    let frozen_txt: String = frozen
        .render_spans(ColorDepth::TrueColor)
        .into_iter()
        .map(|s| s.content.into_owned())
        .collect();
    assert!(frozen_txt.contains("sweeping"));
    assert!(!frozen_txt.contains('█'));
}

#[test]
fn state_summarizer_maps_backends_loaded_models_and_cloud() {
    let ctl = json!({
        "backends": {
            "studio/omlx": {
                "host": "studio",
                "backend": "omlx",
                "models": [{"id": "GLM-4.7-Flash-4bit", "size_gb": 16.5}],
                "used_gb": 16.5,
                "max_gb": 256.0,
                "active_requests": 1,
                "error": null,
                "capabilities": {"load": true, "unload": true, "supervise": false},
            },
            "studio/mtplx": {
                "host": "studio",
                "backend": "mtplx",
                "models": [],
                "error": "connection refused",
                "capabilities": {"load": true, "unload": true, "supervise": true},
            },
            "framework/llama_swap": {
                "host": "framework",
                "backend": "llama_swap",
                "models": [],
                "error": "host down",
                "capabilities": {"load": false, "unload": true, "supervise": false},
            },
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
            "cloud-glm": {
                "memory_gb": null,
                "cloud": true,
                "placements": [],
            }
        }
    });

    let view = summarize(&ctl, &json!({"decisioning": "up"}));
    assert_eq!(view.summary.total_backends, 3);
    assert_eq!(view.summary.serving, 1);
    assert_eq!(view.summary.on_demand, 1);
    assert_eq!(view.summary.down, 1);
    assert_eq!(view.summary.decisioning, "up");
    assert_eq!(view.summary.total_loaded_gb, 16.5);

    let glm = view
        .models
        .iter()
        .find(|m| m.name == "glm-4.7-flash")
        .unwrap();
    assert!(glm.is_loaded);
    assert_eq!(glm.backend_state, "loaded");

    let qwen = view.models.iter().find(|m| m.name == "qwen4-35b").unwrap();
    assert!(!qwen.is_loaded);
    assert_eq!(qwen.backend_state, "available");

    let cloud = view.models.iter().find(|m| m.name == "cloud-glm").unwrap();
    assert_eq!(cloud.backend, "cloud");
    assert_eq!(cloud.placement_kind, "cloud");
}

#[test]
fn palette_fuzzy_ranks_commands_with_nucleo() {
    assert_eq!(fuzzy("").len(), COMMANDS.len());
    let sw = fuzzy("sw");
    assert_eq!(sw[0].name, "sweep");
    let unl = fuzzy("unld");
    assert!(unl.iter().any(|c| c.name == "unload"));
    assert!(fuzzy("zzzzz").is_empty());
}

#[test]
fn state_summarizer_identifies_the_coordinator_node() {
    // The coordinator is the node the controller probes in-process (`source: "local"`).
    // Workers are reached over ssh or by an enrolled agent and must not be labelled so.
    let ctl = json!({
        "backends": {},
        "models": {},
        "nodes": {
            "studio": {"host": "studio", "os": "macos", "online": true, "source": "local"},
            "framework": {"host": "framework", "os": "linux", "online": true, "source": "ssh"},
            "mini": {"host": "mini", "os": "macos", "online": true, "source": "agent"},
        }
    });

    let view = summarize(&ctl, &json!({}));
    assert_eq!(
        view.coordinator.as_deref(),
        Some("studio"),
        "coordinator must be the locally probed node"
    );

    // No local node (e.g. status from an enrolled worker): never guess a coordinator.
    let worker_view = summarize(
        &json!({
            "backends": {},
            "models": {},
            "nodes": {
                "framework": {"host": "framework", "os": "linux", "online": true, "source": "agent"},
            }
        }),
        &json!({}),
    );
    assert_eq!(worker_view.coordinator, None);
}

#[test]
fn coordinator_host_parsing_accepts_urls_and_bare_hosts() {
    use cuttle::tui::app::parse_coordinator_host;
    assert_eq!(parse_coordinator_host("http://10.0.0.30:8099"), "10.0.0.30");
    assert_eq!(parse_coordinator_host("10.0.0.30:8099"), "10.0.0.30");
    assert_eq!(parse_coordinator_host("http://studio.local:8099/"), "studio.local");
    assert_eq!(parse_coordinator_host("studio"), "studio");
    assert_eq!(parse_coordinator_host("http://[::1]:8099"), "[::1]");
    assert_eq!(parse_coordinator_host(""), "127.0.0.1");
}
