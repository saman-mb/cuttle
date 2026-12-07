use axum::{
    extract::Query,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use cuttle::schema::load_and_validate;
use cuttle::tui::app::{AppAction, CuttleApp, Modal};
use cuttle::tui::author::{
    discover_untracked_models, execute_save_to_disk, reload_cluster_services, AuthorFocus,
    AuthorStage, DiscoveredModel,
};
use cuttle::tui::browser::{
    execute_install_plan, parse_hf_hub_response, parse_llmfit_cache_json, BrowserCommand,
    BrowserOutcome, BrowserStage, BrowserState, CatalogModel, DownloadProgress, QuantOption,
};
use cuttle::tui::state::{
    build_host_profiles, load_llmfit_hardware_profiles, HostBackendEndpoint, HostProfile,
};
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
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

const SAMPLE_CLUSTER_YAML: &str = r#"version: 2
name: test-cluster
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
        control_url: http://127.0.0.1:8000
  fallback-node:
    os: linux
    memory_gb: 64
    memory_bandwidth_gbps: 153.6
    backend:
      llama_swap:
        gateway_url: http://127.0.0.1:8080/v1
        control_url: http://127.0.0.1:8080
        launcher: llama-server
models:
  glm-4.7-flash:
    memory_gb: 16.5
    placements:
    - host: studio
      backend: omlx
      model_id: GLM-4.7-Flash-4bit
routing:
  tiers:
    fast:
    - glm-4.7-flash
    mid: []
    heavy: []
  policy:
    idle_minutes: 15
    headroom_gb: 8
"#;

fn sample_catalog() -> Vec<CatalogModel> {
    vec![
        CatalogModel {
            id: "Qwen/Qwen3-Coder-30B-A3B-Instruct".into(),
            provider: "Qwen".into(),
            params_label: "30.5B".into(),
            params_b: 30.5,
            is_moe: true,
            active_params_b: Some(3.3),
            context_length: 131_072,
            release_date: Some("2026-06-01".into()),
            downloads: Some(150_000),
            min_vram_gb: Some(18.4),
            default_quant: "4bit".into(),
            default_format: "mlx".into(),
            quants: vec![
                QuantOption {
                    quant: "4bit".into(),
                    format: "mlx".into(),
                    filename: Some("Qwen3-Coder-30B-A3B-4bit.safetensors".into()),
                    size_bytes: 17 * 1024 * 1024 * 1024,
                    download_url: None,
                },
                QuantOption {
                    quant: "Q4_K_M".into(),
                    format: "gguf".into(),
                    filename: Some("Qwen3-Coder-30B-A3B-Q4_K_M.gguf".into()),
                    size_bytes: 18 * 1024 * 1024 * 1024,
                    download_url: None,
                },
            ],
        },
        CatalogModel {
            id: "meta-llama/Llama-3.3-70B-Instruct".into(),
            provider: "meta-llama".into(),
            params_label: "70.6B".into(),
            params_b: 70.6,
            is_moe: false,
            active_params_b: None,
            context_length: 131_072,
            release_date: Some("2025-12-01".into()),
            downloads: Some(250_000),
            min_vram_gb: Some(46.0),
            default_quant: "Q4_K_M".into(),
            default_format: "gguf".into(),
            quants: vec![QuantOption {
                quant: "Q4_K_M".into(),
                format: "gguf".into(),
                filename: Some("Llama-3.3-70B-Q4_K_M.gguf".into()),
                size_bytes: 42 * 1024 * 1024 * 1024,
                download_url: None,
            }],
        },
        CatalogModel {
            id: "deepseek-ai/DeepSeek-V3-671B".into(),
            provider: "deepseek-ai".into(),
            params_label: "671B".into(),
            params_b: 671.0,
            is_moe: true,
            active_params_b: Some(37.0),
            context_length: 65_536,
            release_date: Some("2026-01-15".into()),
            downloads: Some(300_000),
            min_vram_gb: Some(380.0),
            default_quant: "Q4_K_M".into(),
            default_format: "gguf".into(),
            quants: vec![QuantOption {
                quant: "Q4_K_M".into(),
                format: "gguf".into(),
                filename: Some("DeepSeek-V3-Q4_K_M.gguf".into()),
                size_bytes: 360 * 1024 * 1024 * 1024,
                download_url: None,
            }],
        },
    ]
}

fn sample_hosts() -> Vec<HostProfile> {
    vec![
        HostProfile {
            host: "studio".into(),
            os: "macos".into(),
            chip: Some("Apple M5 Ultra".into()),
            memory_gb: 256.0,
            ceiling_gb: None,
            bandwidth_gbps: Some(992.0),
            bandwidth_is_fallback: false,
            bandwidth_source: "llmfit profile (apple-m5-ultra-256gb)".into(),
            backends: vec![
                HostBackendEndpoint {
                    name: "omlx".into(),
                    control_url: "http://127.0.0.1:8000".into(),
                    gateway_url: "http://127.0.0.1:8000/v1".into(),
                },
                HostBackendEndpoint {
                    name: "llama_swap".into(),
                    control_url: "http://127.0.0.1:8080".into(),
                    gateway_url: "http://127.0.0.1:8080/v1".into(),
                },
            ],
        },
        HostProfile {
            host: "fallback-node".into(),
            os: "linux".into(),
            chip: Some("Unknown GPU".into()),
            memory_gb: 128.0,
            ceiling_gb: Some(110.0),
            bandwidth_gbps: Some(153.6),
            bandwidth_is_fallback: true,
            bandwidth_source: "fallback 153.6 GB/s".into(),
            backends: vec![HostBackendEndpoint {
                name: "llama_swap".into(),
                control_url: "http://10.0.0.50:8080".into(),
                gateway_url: "http://10.0.0.50:8080/v1".into(),
            }],
        },
    ]
}

#[test]
fn footer_shows_author_and_browser_discoverability_and_preserves_existing_keys() {
    let mut app = CuttleApp::new("test-cluster", true);
    let mut term_wide = Terminal::new(TestBackend::new(130, 36)).unwrap();
    term_wide
        .draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let txt_wide = buffer_text(&term_wide);
    assert!(txt_wide.contains("D discover"), "{txt_wide}");
    assert!(txt_wide.contains("a author"), "{txt_wide}");
    assert!(txt_wide.contains("f/H hf-get"), "{txt_wide}");

    let mut term_narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term_narrow
        .draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let txt_narrow = buffer_text(&term_narrow);
    assert!(txt_narrow.contains("D disc"), "{txt_narrow}");
    assert!(txt_narrow.contains("f/H hf-get"), "{txt_narrow}");

    // Existing 'p' on empty/fleet still triggers Probe and 'd' still toggles Decisions
    assert_eq!(app.handle_key(key(KeyCode::Char('p'))), Some(AppAction::Probe));
    app.handle_key(key(KeyCode::Char('d')));
    assert!(app.narrow_drawer_open);
}

#[test]
fn author_discovery_tier_checkboxes_policy_steppers_and_yaml_diff_preview() {
    let tmp = TempDir::new().unwrap();
    let cpath = tmp.path().join("cluster.yaml");
    std::fs::write(&cpath, SAMPLE_CLUSTER_YAML).unwrap();

    let mut app = CuttleApp::new("test-cluster", true);
    app.set_cluster_context(Some(cpath.clone()), 8099, 4000, None);

    // Press 'D' to open Author modal focused on Discovered untracked models
    let act = app.handle_key(key(KeyCode::Char('D')));
    assert_eq!(act, Some(AppAction::DiscoverModels));

    if let Some(Modal::Author(ref mut st)) = app.modal {
        st.set_discovered(vec![DiscoveredModel {
            host: "studio".into(),
            backend: "omlx".into(),
            model_id: "Qwen3-30B-A3B-4bit".into(),
            suggested_alias: "qwen3-30b-a3b-4bit".into(),
            memory_gb: 18.4,
            memory_estimated: false,
            context: Some(65536),
            model_file: None,
            loaded: true,
            staged: false,
        }]);
    } else {
        panic!("expected Author modal");
    }

    let mut term = Terminal::new(TestBackend::new(120, 38)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let ws_txt = buffer_text(&term);
    assert!(ws_txt.contains("Discovered Untracked (1)"), "{ws_txt}");
    assert!(ws_txt.contains("Qwen3-30B-A3B-4bit"), "{ws_txt}");
    assert!(ws_txt.contains("18.4G"), "{ws_txt}");
    assert!(ws_txt.contains("fast"), "{ws_txt}");
    assert!(ws_txt.contains("mid"), "{ws_txt}");
    assert!(ws_txt.contains("heavy"), "{ws_txt}");

    // Press Enter to stage the discovered model with real memory_gb, context, and placement
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    // Toggle 'mid' tier checkbox via '2' and 'heavy' via '3'
    app.handle_key(key(KeyCode::Char('2')));
    app.handle_key(key(KeyCode::Char('3')));

    // Tab -> Tiers -> Policy, step idle_minutes (+5 -> 20), step headroom_gb (+2 -> 10)
    app.handle_key(key(KeyCode::Tab)); // Tiers
    app.handle_key(key(KeyCode::Tab)); // Policy
    app.handle_key(key(KeyCode::Right)); // Idle timeout 15 -> 20
    app.handle_key(key(KeyCode::Down)); // Headroom budget
    app.handle_key(key(KeyCode::Right)); // Headroom 8 -> 10
    app.handle_key(key(KeyCode::Down)); // studio ceiling_gb
    app.handle_key(key(KeyCode::Left)); // studio ceiling_gb 256 -> 252

    // Press 'd' inside authoring to verify inner 'd' refreshes discovery
    let disc_act = app.handle_key(key(KeyCode::Char('d')));
    assert_eq!(disc_act, Some(AppAction::DiscoverModels));

    // Press 'p' inside authoring to preview exact cluster.yaml diff
    assert!(app.handle_key(key(KeyCode::Char('p'))).is_none());
    let mut term = Terminal::new(TestBackend::new(120, 44)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let diff_txt = buffer_text(&term);
    assert!(diff_txt.contains("Exact cluster.yaml Diff Preview"), "{diff_txt}");
    assert!(diff_txt.contains("+   qwen3-30b-a3b-4bit:"), "{diff_txt}");
    assert!(diff_txt.contains("+     memory_gb: 18.4"), "{diff_txt}");
    assert!(diff_txt.contains("+       context: 65536"), "{diff_txt}");
    assert!(diff_txt.contains("schema valid"), "{diff_txt}");

    // Scroll down in DiffPreview to verify lower policy hunk
    app.handle_key(key(KeyCode::PageDown));
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let diff_txt2 = buffer_text(&term);
    assert!(diff_txt2.contains("+     idle_minutes: 20"), "{diff_txt2}");
    assert!(diff_txt2.contains("+     headroom_gb: 10"), "{diff_txt2}");

    // Confirm with 'y' -> returns AppAction::AuthorSaveApply and transitions to Applying
    let save_act = app.handle_key(key(KeyCode::Char('y')));
    match save_act {
        Some(AppAction::AuthorSaveApply {
            cluster_path,
            draft_value,
            summary,
        }) => {
            let (written, backup, _) =
                execute_save_to_disk(&cluster_path, draft_value, &summary).unwrap();
            assert!(backup.is_some(), "expected backup file before overwrite");
            assert!(backup.unwrap().exists());
            let site = load_and_validate(&written).unwrap();
            assert!(site.models_map().unwrap().contains_key("qwen3-30b-a3b-4bit"));
            let tiers = site
                .routing_map()
                .unwrap()
                .get("tiers")
                .unwrap()
                .as_mapping()
                .unwrap();
            assert!(!tiers
                .get("fast")
                .unwrap()
                .as_sequence()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some("qwen3-30b-a3b-4bit")));
            assert!(tiers
                .get("mid")
                .unwrap()
                .as_sequence()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some("qwen3-30b-a3b-4bit")));
            assert!(tiers
                .get("heavy")
                .unwrap()
                .as_sequence()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some("qwen3-30b-a3b-4bit")));
        }
        other => panic!("expected AuthorSaveApply, got {other:?}"),
    }

    if let Some(Modal::Author(ref st)) = app.modal {
        assert_eq!(st.stage, AuthorStage::Applying);
        assert_eq!(st.focus, AuthorFocus::Discovered);
    }
}

#[tokio::test]
async fn author_live_discovery_and_reload_against_mock_servers() {
    let reloaded = Arc::new(Mutex::new(0usize));
    let r_ctl = reloaded.clone();
    let r_rtr = reloaded.clone();

    let mock = Router::new()
        .route(
            "/admin/api/models",
            get(|| async {
                Json(json!({
                    "models": [
                        {"id": "GLM-4.7-Flash-4bit", "loaded": true, "actual_size": 17_716_740_096u64},
                        {"id": "Kimi-Linear-48B-A3B", "loaded": false, "estimated_size": 26_843_545_600u64, "max_context_length": 32768}
                    ]
                }))
            }),
        )
        .route(
            "/running",
            get(|| async { Json(json!({})) }),
        )
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data": []})) }),
        )
        .route(
            "/reload",
            post(move || {
                let r = r_ctl.clone();
                async move {
                    *r.lock().unwrap() += 1;
                    (StatusCode::OK, Json(json!({"ok": true})))
                }
            }),
        )
        .route(
            "/rtr/reload",
            post(move || {
                let r = r_rtr.clone();
                async move {
                    *r.lock().unwrap() += 1;
                    (StatusCode::OK, Json(json!({"ok": true})))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });

    let tmp = TempDir::new().unwrap();
    let cpath = tmp.path().join("cluster.yaml");
    let yaml = SAMPLE_CLUSTER_YAML
        .replace("http://127.0.0.1:8000", &format!("http://127.0.0.1:{port}"))
        .replace("http://127.0.0.1:8080", &format!("http://127.0.0.1:{port}"));
    std::fs::write(&cpath, yaml).unwrap();

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let view = cuttle::tui::state::summarize(&json!({}), &json!({}));
    let items = discover_untracked_models(Some(&cpath), &view, &client).await;

    // GLM-4.7-Flash-4bit is already tracked; only Kimi-Linear-48B-A3B is untracked!
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].model_id, "Kimi-Linear-48B-A3B");
    assert!((items[0].memory_gb - 25.0).abs() < 0.2);
    assert_eq!(items[0].context, Some(32768));
    assert!(!items[0].memory_estimated);

    let (ctl_ok, rtr_ok) = reload_cluster_services(&client, port, port).await;
    assert!(ctl_ok && rtr_ok);
    assert_eq!(*reloaded.lock().unwrap(), 2);
}

#[test]
fn hf_browser_search_autopick_fallback_refusal_overrides_and_progress() {
    let tmp = TempDir::new().unwrap();
    let cpath = tmp.path().join("cluster.yaml");
    std::fs::write(&cpath, SAMPLE_CLUSTER_YAML).unwrap();

    let mut app = CuttleApp::new("test-cluster", true);
    app.set_cluster_context(Some(cpath.clone()), 8099, 4000, None);
    let browser = BrowserState::with_hosts_and_catalog(
        sample_hosts(),
        sample_catalog(),
        Some(cpath),
    );
    app.modal = Some(Modal::Browser(Box::new(browser)));

    let mut term = Terminal::new(TestBackend::new(124, 36)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let initial_txt = buffer_text(&term);
    assert!(initial_txt.contains("studio 992 GB/s"), "{initial_txt}");
    assert!(initial_txt.contains("Qwen/Qwen3-Coder-30B"), "{initial_txt}");
    assert!(initial_txt.contains("MoE"), "{initial_txt}");
    assert!(initial_txt.contains("Perfect"), "{initial_txt}");
    assert!(initial_txt.contains("TooTight"), "{initial_txt}");
    assert!(initial_txt.contains("4bit mlx"), "{initial_txt}");
    assert!(initial_txt.contains("omlx"), "{initial_txt}");

    // Filter live search query for "moe"
    app.handle_key(key(KeyCode::Char('m')));
    app.handle_key(key(KeyCode::Char('o')));
    app.handle_key(key(KeyCode::Char('e')));
    if let Some(Modal::Browser(ref st)) = app.modal {
        assert_eq!(st.candidates.len(), 2);
        assert!(st.candidates.iter().all(|c| c.catalog.is_moe));
    }

    // Clear query (Ctrl+U) and verify fallback-bandwidth host triggers explicit refusal badge!
    app.handle_key(ctrl(KeyCode::Char('u')));
    app.handle_key(key(KeyCode::Tab)); // focus Overrides
    app.handle_key(key(KeyCode::Char('h'))); // switch host -> fallback-node (153.6 GB/s)
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let refused_txt = buffer_text(&term);
    assert!(refused_txt.contains("REFUSED AUTO-PICK"), "{refused_txt}");
    assert!(refused_txt.contains("153.6 GB/s"), "{refused_txt}");

    // Trying to confirm without manual Engine + Quant override must be blocked with error banner
    app.handle_key(key(KeyCode::Enter));
    if let Some(Modal::Browser(ref st)) = app.modal {
        assert!(matches!(st.stage, BrowserStage::Search));
        assert!(st.error_banner.as_deref().unwrap_or("").contains("refused"));
    }

    // Manual overrides: select engine llama_swap and quant Q4_K_M -> allowed to open PlanConfirm!
    app.handle_key(key(KeyCode::Char('e'))); // omlx
    app.handle_key(key(KeyCode::Char('e'))); // llama_swap
    app.handle_key(key(KeyCode::Char('q'))); // 4bit or Q4_K_M
    app.handle_key(key(KeyCode::Char('q'))); // Q4_K_M
    app.handle_key(key(KeyCode::Char('1'))); // toggle fast tier on
    app.handle_key(key(KeyCode::Enter));

    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let plan_txt = buffer_text(&term);
    assert!(plan_txt.contains("Install Plan Confirmation"), "{plan_txt}");
    assert!(plan_txt.contains("fallback-node"), "{plan_txt}");
    assert!(plan_txt.contains("llama_swap"), "{plan_txt}");
    assert!(plan_txt.contains("Disk Space:"), "{plan_txt}");

    // Confirm -> enters Downloading stage with live progress bar
    let confirm_act = app.handle_key(key(KeyCode::Char('y')));
    assert!(matches!(confirm_act, Some(AppAction::BrowserInstall(_))));
    if let Some(Modal::Browser(ref mut st)) = app.modal {
        st.update_progress(DownloadProgress {
            downloaded_bytes: 9 * 1024 * 1024 * 1024,
            total_bytes: 18 * 1024 * 1024 * 1024,
            bytes_per_sec: 125.0 * 1024.0 * 1024.0,
            status: "Downloading weights...".into(),
            phase_step: 0,
        });
    }
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let dl_txt = buffer_text(&term);
    assert!(dl_txt.contains("50.0%"), "{dl_txt}");
    assert!(dl_txt.contains("125.0 MB/s"), "{dl_txt}");
    assert!(dl_txt.contains("Downloading weights..."), "{dl_txt}");

    // Finish install -> Done verification status view
    if let Some(Modal::Browser(ref mut st)) = app.modal {
        st.finish_install(BrowserOutcome {
            ok: true,
            model_alias: "qwen3-coder-30b-a3b-instruct".into(),
            target_host: "fallback-node".into(),
            engine: "llama_swap".into(),
            message: "Placed, loaded, and verified qwen3-coder-30b-a3b-instruct".into(),
            verified: true,
            sample_reply: Some("ok".into()),
            measured_tps: Some(84.2),
            backup_path: None,
        });
    }
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let done_txt = buffer_text(&term);
    assert!(done_txt.contains("completion check passed"), "{done_txt}");
    assert!(done_txt.contains("84.2 t/s"), "{done_txt}");
}

#[test]
fn parses_llmfit_hardware_profile_and_cache_and_hf_hub_response() {
    let tmp = TempDir::new().unwrap();
    let hw_dir = tmp.path().join("hardware");
    std::fs::create_dir_all(&hw_dir).unwrap();
    std::fs::write(
        hw_dir.join("apple-m5-ultra.json"),
        r#"{
          "name": "apple-m5-ultra-256gb",
          "match": { "gpu_name_contains": "Apple M5 Ultra" },
          "hardware": { "total_ram_gb": 256.0, "gpu_memory_bandwidth_gbps": 992.0 }
        }"#,
    )
    .unwrap();
    let profiles = load_llmfit_hardware_profiles(Some(&hw_dir));
    assert_eq!(profiles.len(), 1);

    let site_path = tmp.path().join("cluster.yaml");
    std::fs::write(
        &site_path,
        r#"version: 2
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
  unprofiled:
    os: linux
    chip: Generic GPU
    memory_gb: 64
    backend:
      llama_swap:
        gateway_url: http://10.0.0.50:8080/v1
models:
  x:
    memory_gb: 4
    placements: [{host: studio, backend: omlx, model_id: X}]
routing:
  tiers: {fast: [x]}
"#,
    )
    .unwrap();
    let site = load_and_validate(&site_path).unwrap();
    let view = cuttle::tui::state::summarize(&json!({}), &json!({}));
    let hosts = build_host_profiles(Some(&site), &view, &profiles);
    let studio = hosts.iter().find(|h| h.host == "studio").unwrap();
    assert_eq!(studio.bandwidth_gbps, Some(992.0));
    assert!(!studio.bandwidth_is_fallback);

    let unprof = hosts.iter().find(|h| h.host == "unprofiled").unwrap();
    assert!(unprof.bandwidth_is_fallback);

    let cache_json = json!({
        "version": 4,
        "models": [{
            "name": "baidu/ERNIE-5.5-Flash-Preview",
            "provider": "baidu",
            "parameter_count": "299.5B",
            "parameters_raw": 299559241286u64,
            "min_vram_gb": 174.2,
            "quantization": "Q4_K_M",
            "context_length": 131072,
            "is_moe": true,
            "active_parameters": 20536190164u64,
            "format": "gguf"
        }]
    })
    .to_string();
    let parsed_cache = parse_llmfit_cache_json(&cache_json, "moe", 10);
    assert_eq!(parsed_cache.len(), 1);
    assert!(parsed_cache[0].is_moe);
    assert!(parsed_cache[0].active_params_b.unwrap() > 20.0);

    let hf_json = json!([{
        "id": "bartowski/Qwen3-30B-A3B-GGUF",
        "downloads": 50000,
        "tags": ["gguf", "moe"],
        "siblings": [
            {"rfilename": "Qwen3-30B-A3B-Q4_K_M.gguf", "size": 18_500_000_000u64}
        ]
    }]);
    let parsed_hf = parse_hf_hub_response(&hf_json);
    assert_eq!(parsed_hf.len(), 1);
    assert_eq!(parsed_hf[0].quants[0].quant, "Q4_K_M");
    assert_eq!(parsed_hf[0].quants[0].size_bytes, 18_500_000_000u64);
}

#[tokio::test]
async fn browser_executes_download_autoplace_reload_and_verify() {
    let ensures = Arc::new(Mutex::new(Vec::<String>::new()));
    let ens_clone = ensures.clone();
    let payload_bytes = vec![b'G'; 64 * 1024];
    let dl_bytes = payload_bytes.clone();

    let mock = Router::new()
        .route(
            "/weights.gguf",
            get(move || {
                let b = dl_bytes.clone();
                async move { (StatusCode::OK, b) }
            }),
        )
        .route("/reload", post(|| async { (StatusCode::OK, Json(json!({"ok": true}))) }))
        .route(
            "/ensure",
            post(move |Query(q): Query<HashMap<String, String>>| {
                let e = ens_clone.clone();
                async move {
                    if let Some(m) = q.get("model") {
                        e.lock().unwrap().push(m.clone());
                    }
                    (StatusCode::OK, Json(json!({"status": "loaded"})))
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{"message": {"content": "ok"}}],
                    "usage": {"completion_tokens": 2}
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });

    let tmp = TempDir::new().unwrap();
    let cpath = tmp.path().join("cluster.yaml");
    std::fs::write(&cpath, SAMPLE_CLUSTER_YAML).unwrap();
    let dest = tmp.path().join("models").join("weights.gguf");

    let mut state = BrowserState::with_hosts_and_catalog(
        sample_hosts(),
        vec![CatalogModel {
            id: "test/Tiny-4B".into(),
            provider: "test".into(),
            params_label: "4B".into(),
            params_b: 4.0,
            is_moe: false,
            active_params_b: None,
            context_length: 32768,
            release_date: None,
            downloads: None,
            min_vram_gb: Some(3.2),
            default_quant: "Q4_K_M".into(),
            default_format: "gguf".into(),
            quants: vec![QuantOption {
                quant: "Q4_K_M".into(),
                format: "gguf".into(),
                filename: Some("weights.gguf".into()),
                size_bytes: payload_bytes.len() as u64,
                download_url: Some(format!("http://127.0.0.1:{port}/weights.gguf")),
            }],
        }],
        Some(cpath.clone()),
    );
    state.controller_port = port;
    state.router_port = port;
    state.cycle_host(1); // fallback-node (has llama_swap)
    state.cycle_engine_override(2); // llama_swap
    state.cycle_quant_override(1); // Q4_K_M

    let mut plan = state.build_plan_for_selected().unwrap();
    plan.dest_path = Some(dest.clone());
    plan.missing_engine = false;

    let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let outcome = execute_install_plan(plan, &client, ptx).await.unwrap();
    assert!(outcome.ok);
    assert!(outcome.verified);
    assert_eq!(outcome.sample_reply.as_deref(), Some("ok"));
    assert!(outcome.backup_path.is_some());
    assert_eq!(std::fs::read(&dest).unwrap().len(), payload_bytes.len());

    let mut saw_phases = Vec::new();
    while let Ok(p) = prx.try_recv() {
        saw_phases.push(p.phase_step);
    }
    assert!(saw_phases.contains(&0));
    assert!(saw_phases.contains(&1));
    assert!(saw_phases.contains(&2));
    assert_eq!(ensures.lock().unwrap().as_slice(), &["tiny-4b"]);

    let site = load_and_validate(&cpath).unwrap();
    assert!(site.models_map().unwrap().contains_key("tiny-4b"));

    // Verify BrowserCommand flow on Escape in Done stage
    state.finish_install(outcome);
    assert!(matches!(
        state.handle_key(key(KeyCode::Esc)),
        Some(BrowserCommand::Close)
    ));
}

#[test]
fn author_legacy_tiers_and_validation_blocks_invalid_save() {
    let tmp = TempDir::new().unwrap();
    let cpath = tmp.path().join("cluster.yaml");
    std::fs::write(
        &cpath,
        r#"version: 2
hosts:
  studio:
    os: macos
    memory_gb: 32
    ceiling_gb: 24
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
models:
  big-model:
    memory_gb: 22
    placements:
    - host: studio
      backend: omlx
      model_id: Big-Model
routing:
  tiers:
    trivial: []
    normal: [big-model]
    heavy: []
  policy:
    idle_minutes: 15
    headroom_gb: 8
"#,
    )
    .unwrap();

    let mut app = CuttleApp::new("legacy", true);
    app.set_cluster_context(Some(cpath), 8099, 4000, None);
    let act = app.handle_key(key(KeyCode::Char('a')));
    assert_eq!(act, Some(AppAction::DiscoverModels));

    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let txt = buffer_text(&term);
    assert!(txt.contains("fast/trivial"), "{txt}");
    assert!(txt.contains("mid/normal"), "{txt}");

    // Toggle fast/trivial -> writes to `trivial` tier
    app.handle_key(key(KeyCode::Char('1')));

    // Lower studio ceiling_gb from 24 -> 20 (< big-model 22 GB!) to trigger schema error
    app.handle_key(key(KeyCode::Tab)); // Policy
    app.handle_key(key(KeyCode::Down)); // Headroom
    app.handle_key(key(KeyCode::Down)); // studio ceiling
    app.handle_key(key(KeyCode::Left)); // 24 -> 20
    app.handle_key(key(KeyCode::Char('p'))); // DiffPreview

    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    let diff_txt = buffer_text(&term);
    assert!(diff_txt.contains("schema err"), "{diff_txt}");
    assert!(diff_txt.contains("exceeds host"), "{diff_txt}");

    // Confirming with 'y' must be refused while schema errors exist
    assert!(app.handle_key(key(KeyCode::Char('y'))).is_none());
    term.draw(|f| app.render(f, Duration::from_millis(33)))
        .unwrap();
    assert!(buffer_text(&term).contains("Fix validation errors before saving"));
}

#[tokio::test]
async fn download_with_resume_uses_http_range_for_part_file() {
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use cuttle::tui::browser::download_with_resume;

    let full = b"HELLO-CUTTLE-RESUME-WORLD".to_vec();
    let full_for_route = full.clone();
    let mock = Router::new().route(
        "/model.gguf",
        get(move |headers: HeaderMap| {
            let data = full_for_route.clone();
            async move {
                if let Some(range) = headers.get("range").and_then(|v| v.to_str().ok()) {
                    if let Some(start_str) = range.strip_prefix("bytes=").and_then(|r| r.strip_suffix('-')) {
                        if let Ok(start) = start_str.parse::<usize>() {
                            return (StatusCode::PARTIAL_CONTENT, data[start..].to_vec())
                                .into_response();
                        }
                    }
                }
                (StatusCode::OK, data).into_response()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("model.gguf");
    let part = dest.with_extension("part");
    std::fs::write(&part, b"HELLO-CUTTLE-").unwrap();

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let (ptx, _prx) = tokio::sync::mpsc::unbounded_channel();
    download_with_resume(
        &client,
        &format!("http://127.0.0.1:{port}/model.gguf"),
        &dest,
        full.len() as u64,
        &ptx,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), full);
    assert!(!part.exists());
}

#[test]
fn hotkeys_f_and_h_and_palette_open_author_and_browser() {
    let mut app = CuttleApp::new("test", true);

    assert_eq!(
        app.handle_key(key(KeyCode::Char('f'))),
        Some(AppAction::BrowserSearch(String::new()))
    );
    assert!(matches!(app.modal, Some(Modal::Browser(_))));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());

    assert_eq!(
        app.handle_key(key(KeyCode::Char('H'))),
        Some(AppAction::BrowserSearch(String::new()))
    );
    assert!(matches!(app.modal, Some(Modal::Browser(_))));
    app.handle_key(key(KeyCode::Esc));

    // Palette :discover -> Author(Discovered)
    app.handle_key(key(KeyCode::Char(':')));
    for ch in "discover".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::DiscoverModels)
    );
    assert!(matches!(app.modal, Some(Modal::Author(_))));
    app.handle_key(key(KeyCode::Esc));

    // Palette :browse -> BrowserSearch
    app.handle_key(key(KeyCode::Char(':')));
    for ch in "browse".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::BrowserSearch(String::new()))
    );
    assert!(matches!(app.modal, Some(Modal::Browser(_))));
}

fn guard_catalog(id: &str, params_b: f64) -> CatalogModel {
    CatalogModel {
        id: id.into(),
        provider: "test".into(),
        params_label: format!("{params_b}B"),
        params_b,
        is_moe: false,
        active_params_b: None,
        context_length: 32768,
        release_date: None,
        downloads: None,
        min_vram_gb: None,
        default_quant: "Q4_K_M".into(),
        default_format: "gguf".into(),
        quants: vec![QuantOption {
            quant: "Q4_K_M".into(),
            format: "gguf".into(),
            filename: Some("weights.gguf".into()),
            size_bytes: (params_b * 0.6 * 1024_f64.powi(3)) as u64,
            download_url: Some("http://127.0.0.1:1/weights.gguf".into()),
        }],
    }
}

fn guard_host(name: &str, backend: &str, ceiling_gb: Option<f64>) -> HostProfile {
    HostProfile {
        host: name.into(),
        os: "linux".into(),
        chip: None,
        memory_gb: ceiling_gb.unwrap_or(64.0),
        ceiling_gb,
        bandwidth_gbps: Some(900.0),
        bandwidth_is_fallback: false,
        bandwidth_source: "test".into(),
        backends: vec![HostBackendEndpoint {
            name: backend.into(),
            control_url: "http://127.0.0.1:8080".into(),
            gateway_url: "http://127.0.0.1:8080/v1".into(),
        }],
    }
}

#[test]
fn browser_plan_refuses_a_model_over_the_host_ceiling() {
    let tmp = TempDir::new().unwrap();
    let cpath = tmp.path().join("cluster.yaml");
    std::fs::write(&cpath, SAMPLE_CLUSTER_YAML).unwrap();
    let mut state = BrowserState::with_hosts_and_catalog(
        vec![guard_host("fallback-node", "llama_swap", Some(4.0))],
        vec![guard_catalog("test/Big-30B", 30.0)],
        Some(cpath),
    );
    state.cycle_engine_override(2);
    let err = state.build_plan_for_selected().unwrap_err();
    assert!(err.contains("ceiling"), "unexpected error: {err}");
}

#[test]
fn browser_plan_refuses_when_cluster_lacks_the_engine_backend() {
    let tmp = TempDir::new().unwrap();
    let cpath = tmp.path().join("cluster.yaml");
    // Cluster has llama_swap for fallback-node but not for this host profile.
    std::fs::write(&cpath, SAMPLE_CLUSTER_YAML).unwrap();
    let mut state = BrowserState::with_hosts_and_catalog(
        vec![guard_host("studio", "llama_swap", None)],
        vec![guard_catalog("test/Tiny-4B", 4.0)],
        Some(cpath),
    );
    state.cycle_engine_override(2);
    let err = state.build_plan_for_selected().unwrap_err();
    assert!(err.contains("backend"), "unexpected error: {err}");
}

#[test]
fn catalog_parsers_skip_non_generative_and_unsized_entries() {
    let cache = json!({
        "version": 4,
        "models": [
            {"name": "BAAI/bge-small-en-v1.5", "provider": "BAAI", "parameter_count": "33.4M", "min_vram_gb": 0.1, "format": "gguf"},
            {"name": "cross-encoder/ms-marco-MiniLM", "parameter_count": "22.7M", "format": "gguf"},
            {"name": "openai/whisper-large-v3", "parameter_count": "1.5B", "format": "gguf"},
            {"name": "acme/Mystery-Model", "format": "gguf"},
            {"name": "acme/Qwen3-8B-Instruct", "parameter_count": "8B", "format": "gguf"},
            {"name": "acme/Mystery-Big", "min_vram_gb": 90.0, "format": "gguf"}
        ]
    })
    .to_string();
    let parsed = parse_llmfit_cache_json(&cache, "", 10);
    let ids: Vec<&str> = parsed.iter().map(|m| m.id.as_str()).collect();
    assert!(ids.contains(&"acme/Qwen3-8B-Instruct"), "{ids:?}");
    assert!(ids.contains(&"acme/Mystery-Big"), "{ids:?}");
    assert!(!ids.iter().any(|id| id.contains("bge")), "{ids:?}");
    assert!(!ids.iter().any(|id| id.contains("whisper")), "{ids:?}");
    assert!(!ids.contains(&"acme/Mystery-Model"), "{ids:?}");
    let big = parsed.iter().find(|m| m.id == "acme/Mystery-Big").unwrap();
    assert!(big.params_b > 100.0, "derived params from vram: {}", big.params_b);

    let hf = json!([
        {"id": "BAAI/bge-base-en-v1.5", "pipeline_tag": "feature-extraction", "tags": ["sentence-transformers"], "siblings": []},
        {"id": "acme/Embed-X", "pipeline_tag": "feature-extraction", "siblings": []},
        {"id": "acme/Llama-3-8B-Instruct", "pipeline_tag": "text-generation", "siblings": [{"rfilename": "model.Q4_K_M.gguf", "size": 5_000_000_000u64}]},
        {"id": "acme/Unsized-Model", "pipeline_tag": "text-generation", "siblings": []}
    ]);
    let parsed_hf = parse_hf_hub_response(&hf);
    assert_eq!(parsed_hf.len(), 1, "{:?}", parsed_hf.iter().map(|m| &m.id).collect::<Vec<_>>());
    assert_eq!(parsed_hf[0].id, "acme/Llama-3-8B-Instruct");
}

#[test]
fn browser_renders_search_error_instead_of_claiming_no_results() {
    use cuttle::tui::browser::{render_browser_modal, BrowserState};
    use cuttle::tui::theme::ColorDepth;
    let mut state = BrowserState::with_hosts_and_catalog(sample_hosts(), vec![], None);
    state.search_error = Some("Hugging Face unreachable (timed out)".into());
    let mut term = Terminal::new(TestBackend::new(130, 40)).unwrap();
    term.draw(|f| {
        let area = f.area();
        render_browser_modal(&state, f, area, ColorDepth::TrueColor);
    })
    .unwrap();
    let txt = buffer_text(&term);
    assert!(txt.contains("Search failed"), "{txt}");
    assert!(txt.contains("unreachable"), "{txt}");
}
