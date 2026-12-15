use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use cuttle::model_get::{
    build_install_plan, build_install_plan_with_engine_probe, download_hf_files,
    download_plan_weights, ensure_engine_installed, format_install_plan, hub_http_client,
    init_minimal_cluster_for_plan, install_llama_cpp_no_clobber_with, load_and_verify,
    place_and_apply, pull_ollama_model, resolve_model, resolved_from_summary, search_models,
    ApplyOptions, DownloadProgress, DownloadStatus, EngineEnsureOutcome, GgufQuantVariant,
    HfModelSummary, HubConfig, ModelFormat, PlanOptions, RepoFile, TargetEngine,
};
use cuttle::engines::{Release, ReleaseAsset};
use cuttle::schema::load_and_validate;
use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use tar::{Builder, Header};
use tempfile::TempDir;
use tokio::net::TcpListener;

#[derive(Default)]
struct MockHubState {
    search_hits: usize,
    reloaded: bool,
    ensured_models: Vec<String>,
    completion_requests: Vec<Value>,
    ollama_pulled: Vec<String>,
    blobs: HashMap<String, Vec<u8>>,
    range_requests: Vec<(String, String)>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn start_mock_hub(
    gguf_bytes: Vec<u8>,
    mlx_bytes: Vec<u8>,
    mlx_cfg_bytes: Vec<u8>,
) -> (String, Arc<Mutex<MockHubState>>) {
    let gguf_sha = sha256_hex(&gguf_bytes);
    let mlx_sha = sha256_hex(&mlx_bytes);
    let gguf_len = gguf_bytes.len() as u64;
    let mlx_len = mlx_bytes.len() as u64;
    let cfg_len = mlx_cfg_bytes.len() as u64;

    let mut blobs = HashMap::new();
    blobs.insert(
        "Qwen/Qwen2.5-0.5B-Instruct-GGUF/qwen2.5-0.5b-instruct-q4_k_m.gguf".to_string(),
        gguf_bytes.clone(),
    );
    blobs.insert(
        "Qwen/Qwen2.5-0.5B-Instruct-GGUF/qwen2.5-0.5b-instruct-q8_0.gguf".to_string(),
        gguf_bytes.clone(),
    );
    blobs.insert(
        "mlx-community/Qwen2.5-0.5B-Instruct-4bit/model.safetensors".to_string(),
        mlx_bytes,
    );
    blobs.insert(
        "mlx-community/Qwen2.5-0.5B-Instruct-4bit/config.json".to_string(),
        mlx_cfg_bytes.clone(),
    );

    let state = Arc::new(Mutex::new(MockHubState {
        blobs,
        ..Default::default()
    }));

    let gguf_sha_search = gguf_sha.clone();
    let gguf_sha_detail = gguf_sha.clone();
    let mlx_sha_detail = mlx_sha.clone();

    let app = Router::new()
        .route(
            "/api/models",
            get(move |State(st): State<Arc<Mutex<MockHubState>>>, Query(q): Query<HashMap<String, String>>| {
                let gguf_sha = gguf_sha_search.clone();
                async move {
                    st.lock().unwrap().search_hits += 1;
                    let query = q.get("search").map(|s| s.to_ascii_lowercase()).unwrap_or_default();
                    let mut items = vec![
                        json!({
                            "id": "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
                            "author": "Qwen",
                            "downloads": 500000,
                            "likes": 200,
                            "tags": ["gguf", "text-generation"],
                            "pipeline_tag": "text-generation",
                            "gguf": { "context_length": 32768 },
                            "siblings": [
                                {
                                    "rfilename": "qwen2.5-0.5b-instruct-q4_k_m.gguf",
                                    "size": gguf_len,
                                    "lfs": { "sha256": gguf_sha, "size": gguf_len }
                                },
                                {
                                    "rfilename": "qwen2.5-0.5b-instruct-q8_0.gguf",
                                    "size": gguf_len,
                                    "lfs": { "sha256": gguf_sha, "size": gguf_len }
                                },
                                {
                                    "rfilename": "mmproj-model-f16.gguf",
                                    "size": 128
                                }
                            ]
                        }),
                        json!({
                            "id": "mlx-community/Qwen2.5-0.5B-Instruct-4bit",
                            "author": "mlx-community",
                            "downloads": 15000,
                            "likes": 12,
                            "library_name": "mlx",
                            "tags": ["mlx", "safetensors"],
                            "pipeline_tag": "text-generation",
                            "siblings": [
                                {
                                    "rfilename": "model.safetensors",
                                    "size": mlx_len,
                                    "lfs": { "sha256": mlx_sha, "size": mlx_len }
                                },
                                {
                                    "rfilename": "config.json",
                                    "size": cfg_len
                                }
                            ]
                        }),
                        json!({
                            "id": "bartowski/Qwen3-30B-A3B-GGUF",
                            "author": "bartowski",
                            "downloads": 95000,
                            "likes": 80,
                            "tags": ["gguf", "moe"],
                            "pipeline_tag": "text-generation",
                            "siblings": [
                                { "rfilename": "Qwen3-30B-A3B-Q4_K_M-00001-of-00002.gguf", "size": 1000 },
                                { "rfilename": "Qwen3-30B-A3B-Q4_K_M-00002-of-00002.gguf", "size": 2000 }
                            ]
                        }),
                    ];
                    if !query.is_empty() {
                        let terms: Vec<&str> = query.split_whitespace().collect();
                        items.retain(|m| {
                            let id = m["id"].as_str().unwrap_or("").to_ascii_lowercase();
                            let tags = m["tags"].to_string().to_ascii_lowercase();
                            terms.iter().all(|t| id.contains(t) || tags.contains(t))
                        });
                    }
                    Json(Value::Array(items))
                }
            }),
        )
        .route(
            "/api/models/{owner}/{repo}",
            get(move |AxumPath((owner, repo)): AxumPath<(String, String)>| {
                let gguf_sha = gguf_sha_detail.clone();
                let mlx_sha = mlx_sha_detail.clone();
                async move {
                    let id = format!("{owner}/{repo}");
                    if id == "Qwen/Qwen2.5-0.5B-Instruct-GGUF" {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "id": id,
                                "author": owner,
                                "downloads": 500000,
                                "tags": ["gguf", "text-generation"],
                                "pipeline_tag": "text-generation",
                                "gguf": { "context_length": 32768 },
                                "siblings": [
                                    { "rfilename": "qwen2.5-0.5b-instruct-q4_k_m.gguf" },
                                    { "rfilename": "qwen2.5-0.5b-instruct-q8_0.gguf" }
                                ]
                            })),
                        )
                    } else if id == "mlx-community/Qwen2.5-0.5B-Instruct-4bit" {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "id": id,
                                "author": owner,
                                "downloads": 15000,
                                "library_name": "mlx",
                                "tags": ["mlx", "safetensors"],
                                "pipeline_tag": "text-generation",
                                "siblings": [
                                    {
                                        "rfilename": "model.safetensors",
                                        "size": mlx_len,
                                        "lfs": { "sha256": mlx_sha, "size": mlx_len }
                                    },
                                    {
                                        "rfilename": "config.json",
                                        "size": cfg_len
                                    }
                                ]
                            })),
                        )
                    } else {
                        let _ = gguf_sha;
                        (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" })))
                    }
                }
            }),
        )
        .route(
            "/api/models/{owner}/{repo}/tree/main",
            get(move |AxumPath((owner, repo)): AxumPath<(String, String)>| {
                let gguf_sha = gguf_sha.clone();
                async move {
                    let id = format!("{owner}/{repo}");
                    if id == "Qwen/Qwen2.5-0.5B-Instruct-GGUF" {
                        (
                            StatusCode::OK,
                            Json(json!([
                                {
                                    "type": "file",
                                    "path": "qwen2.5-0.5b-instruct-q4_k_m.gguf",
                                    "size": gguf_len,
                                    "lfs": { "oid": gguf_sha, "size": gguf_len }
                                },
                                {
                                    "type": "file",
                                    "path": "qwen2.5-0.5b-instruct-q8_0.gguf",
                                    "size": gguf_len,
                                    "lfs": { "oid": gguf_sha, "size": gguf_len }
                                },
                                {
                                    "type": "file",
                                    "path": "mmproj-model-f16.gguf",
                                    "size": 128
                                }
                            ])),
                        )
                    } else {
                        (StatusCode::NOT_FOUND, Json(json!([])))
                    }
                }
            }),
        )
        .route(
            "/{owner}/{repo}/raw/main/{*file}",
            get(move |State(st): State<Arc<Mutex<MockHubState>>>, AxumPath((owner, repo, file)): AxumPath<(String, String, String)>| async move {
                let key = format!("{owner}/{repo}/{file}");
                if let Some(bytes) = st.lock().unwrap().blobs.get(&key).cloned() {
                    (StatusCode::OK, bytes).into_response()
                } else {
                    (StatusCode::NOT_FOUND, "not found").into_response()
                }
            }),
        )
        .route(
            "/{owner}/{repo}/resolve/main/{*file}",
            get(move |State(st): State<Arc<Mutex<MockHubState>>>, headers: HeaderMap, AxumPath((owner, repo, file)): AxumPath<(String, String, String)>| async move {
                let key = format!("{owner}/{repo}/{file}");
                let bytes = {
                    let g = st.lock().unwrap();
                    g.blobs.get(&key).cloned()
                };
                let Some(bytes) = bytes else {
                    return (StatusCode::NOT_FOUND, "not found").into_response();
                };
                let total = bytes.len();
                if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                    st.lock().unwrap().range_requests.push((key, range_hdr.to_string()));
                    if let Some(rest) = range_hdr.strip_prefix("bytes=") {
                        let start_str = rest.split('-').next().unwrap_or("0");
                        if let Ok(start) = start_str.parse::<usize>() {
                            if start < total {
                                let slice = bytes[start..].to_vec();
                                let cr = format!("bytes {start}-{}/{total}", total - 1);
                                return (
                                    StatusCode::PARTIAL_CONTENT,
                                    [(header::CONTENT_RANGE, cr)],
                                    Body::from(slice),
                                )
                                    .into_response();
                            }
                            return (StatusCode::RANGE_NOT_SATISFIABLE, "range").into_response();
                        }
                    }
                }
                (StatusCode::OK, Body::from(bytes)).into_response()
            }),
        )
        // Ollama registry + daemon endpoints
        .route(
            "/v2/library/{name}/manifests/{tag}",
            get(|AxumPath((name, tag)): AxumPath<(String, String)>| async move {
                let _ = (name, tag);
                Json(json!({
                    "schemaVersion": 2,
                    "config": { "size": 512 },
                    "layers": [
                        {
                            "mediaType": "application/vnd.ollama.image.model",
                            "digest": "sha256:deadbeef",
                            "size": 2_000_000_000u64
                        },
                        {
                            "mediaType": "application/vnd.ollama.image.template",
                            "digest": "sha256:cafebabe",
                            "size": 1024
                        }
                    ]
                }))
            }),
        )
        .route(
            "/api/pull",
            post(|State(st): State<Arc<Mutex<MockHubState>>>, Json(body): Json<Value>| async move {
                let name = body["name"].as_str().unwrap_or("").to_string();
                st.lock().unwrap().ollama_pulled.push(name);
                let ndjson = concat!(
                    "{\"status\":\"pulling manifest\"}\n",
                    "{\"status\":\"pulling layer\",\"total\":2000001536,\"completed\":1000000000}\n",
                    "{\"status\":\"pulling layer\",\"total\":2000001536,\"completed\":2000001536}\n",
                    "{\"status\":\"verifying sha256 digest\"}\n",
                    "{\"status\":\"success\"}\n"
                );
                (StatusCode::OK, ndjson)
            }),
        )
        .route(
            "/api/tags",
            get(|State(st): State<Arc<Mutex<MockHubState>>>| async move {
                let pulled = st.lock().unwrap().ollama_pulled.clone();
                let models: Vec<Value> = pulled
                    .into_iter()
                    .map(|name| json!({ "name": name, "size": 2_000_001_536u64 }))
                    .collect();
                Json(json!({ "models": models }))
            }),
        )
        .route(
            "/api/show",
            post(|| async {
                Json(json!({
                    "model_info": {
                        "llama.context_length": 131072
                    }
                }))
            }),
        )
        // Mock controller & OpenAI backend endpoints
        .route(
            "/reload",
            post(|State(st): State<Arc<Mutex<MockHubState>>>| async move {
                st.lock().unwrap().reloaded = true;
                Json(json!({ "ok": true }))
            }),
        )
        .route(
            "/ensure",
            post(|State(st): State<Arc<Mutex<MockHubState>>>, Query(q): Query<HashMap<String, String>>| async move {
                let model = q.get("model").cloned().unwrap_or_default();
                st.lock().unwrap().ensured_models.push(model.clone());
                Json(json!({ "model": model, "status": "loaded" }))
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "data": [
                        { "id": "test-model" },
                        { "id": "qwen2.5-0.5b-instruct-q4_k_m.gguf" }
                    ]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|State(st): State<Arc<Mutex<MockHubState>>>, Json(body): Json<Value>| async move {
                st.lock().unwrap().completion_requests.push(body);
                Json(json!({
                    "id": "chatcmpl-test",
                    "choices": [{ "message": { "role": "assistant", "content": "OK" } }]
                }))
            }),
        )
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{port}"), state)
}

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn sample_cluster(dir: &Path, backend_block: &str) -> PathBuf {
    let path = dir.join("cluster.yaml");
    let rp = free_port();
    let cp = free_port();
    let lp = free_port();
    std::fs::write(
        &path,
        format!(
            r#"version: 2
name: test-cluster
gateway:
  port: {rp}
  controller_port: {cp}
  litellm_port: {lp}
hosts:
  studio:
    os: macos
    memory_gb: 64
    ceiling_gb: 56
    backend:
{backend_block}
models:
  existing-model:
    memory_gb: 4
    placements:
      - host: studio
        backend: omlx
        model_id: existing-model
routing:
  tiers:
    trivial: [existing-model]
    normal: [existing-model]
    heavy: []
"#
        ),
    )
    .unwrap();
    path
}

fn build_fake_llama_tar_gz(binary_bytes: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut enc);
        let mut h = Header::new_gnu();
        h.set_size(binary_bytes.len() as u64);
        h.set_mode(0o755);
        h.set_cksum();
        tar.append_data(&mut h, "build/bin/llama-server", binary_bytes)
            .unwrap();
        tar.finish().unwrap();
    }
    enc.finish().unwrap()
}

#[tokio::test]
async fn hf_search_tree_detail_and_offline_cache_fallback() {
    let tmp = TempDir::new().unwrap();
    let gguf = vec![b'G'; 4096];
    let mlx = vec![b'M'; 8192];
    let mlx_cfg = br#"{"max_position_embeddings": 65536}"#.to_vec();
    let (base, state) = start_mock_hub(gguf, mlx, mlx_cfg).await;

    let mut cfg = HubConfig::with_base_url(&base, tmp.path());
    let client = hub_http_client(&cfg).unwrap();

    // 1. Live search parses GGUF quants, split MoE, MLX sizes, and excludes mmproj
    let results = search_models(&client, &cfg, "qwen", 10).await.unwrap();
    assert_eq!(results.len(), 3);
    let gguf_repo = results
        .iter()
        .find(|m| m.id == "Qwen/Qwen2.5-0.5B-Instruct-GGUF")
        .unwrap();
    assert_eq!(gguf_repo.format, ModelFormat::Gguf);
    assert_eq!(gguf_repo.parameter_count.as_deref(), Some("0.5B"));
    assert_eq!(gguf_repo.quant_variants.len(), 2);
    assert_eq!(gguf_repo.quant_variants[0].quant, "Q4_K_M");
    assert_eq!(gguf_repo.context_length, Some(32768));

    let moe_repo = results
        .iter()
        .find(|m| m.id == "bartowski/Qwen3-30B-A3B-GGUF")
        .unwrap();
    assert!(moe_repo.is_moe);
    assert_eq!(moe_repo.quant_variants[0].total_bytes, 3000);
    assert!(moe_repo.quant_variants[0].is_split);

    let mlx_repo = results
        .iter()
        .find(|m| m.id == "mlx-community/Qwen2.5-0.5B-Instruct-4bit")
        .unwrap();
    assert_eq!(mlx_repo.format, ModelFormat::Mlx);
    assert_eq!(mlx_repo.total_bytes, Some(8192 + 34));

    // 2. Detail fetch merges `/tree/main` + `config.json` context
    let resolved = resolve_model(
        &client,
        &cfg,
        "mlx-community/Qwen2.5-0.5B-Instruct-4bit",
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(resolved.format, ModelFormat::Mlx);
    assert_eq!(resolved.context, 65536);
    assert_eq!(resolved.quant.as_deref(), Some("4bit"));
    assert_eq!(resolved.download_bytes, 8192 + 34);

    let resolved_q8 = resolve_model(
        &client,
        &cfg,
        "Qwen/Qwen2.5-0.5B-Instruct-GGUF:q8_0",
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(resolved_q8.quant.as_deref(), Some("Q8_0"));
    assert_eq!(resolved_q8.context, 32768);

    // 3. Offline fallback uses cached search + llmfit hf_models_cache.json
    let llmfit_cache = tmp.path().join("hf_models_cache.json");
    std::fs::write(
        &llmfit_cache,
        serde_json::to_string(&json!({
            "version": 4,
            "models": [{
                "name": "offline-org/Gemma-Offline-9B-GGUF",
                "provider": "offline-org",
                "parameter_count": "9B",
                "parameters_raw": 9000000000u64,
                "min_vram_gb": 5.5,
                "quantization": "Q4_K_M",
                "context_length": 8192,
                "is_moe": false,
                "format": "gguf",
                "gguf_sources": []
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    cfg.offline = true;
    let prev_hits = state.lock().unwrap().search_hits;
    let offline_qwen = search_models(&client, &cfg, "qwen", 5).await.unwrap();
    assert!(!offline_qwen.is_empty());
    assert!(offline_qwen.iter().all(|m| m.from_cache));
    let offline_gemma = search_models(&client, &cfg, "gemma-offline", 5)
        .await
        .unwrap();
    assert_eq!(offline_gemma.len(), 1);
    assert_eq!(offline_gemma[0].id, "offline-org/Gemma-Offline-9B-GGUF");
    assert_eq!(state.lock().unwrap().search_hits, prev_hits);

    // 4. Network error automatically falls back to cache
    cfg.offline = false;
    cfg.hf_api_base = format!("http://127.0.0.1:{}", free_port());
    let fallback = search_models(&client, &cfg, "gemma-offline", 5).await.unwrap();
    assert_eq!(fallback.len(), 1);
}

#[tokio::test]
async fn ollama_resolution_plan_preview_and_pull() {
    let tmp = TempDir::new().unwrap();
    let (base, state) = start_mock_hub(vec![], vec![], vec![]).await;
    let cfg = HubConfig::with_base_url(&base, tmp.path());
    let client = hub_http_client(&cfg).unwrap();

    let resolved = resolve_model(&client, &cfg, "llama3.2:latest", None, None)
        .await
        .unwrap();
    assert_eq!(resolved.format, ModelFormat::Ollama);
    assert_eq!(resolved.display_id, "llama3.2:latest");
    assert_eq!(resolved.download_bytes, 2_000_001_536);

    let cluster_path = sample_cluster(
        tmp.path(),
        "      omlx:\n        gateway_url: http://127.0.0.1:8000/v1\n        control_url: http://127.0.0.1:8000\n",
    );
    let site = load_and_validate(&cluster_path).unwrap();

    // Missing local ollama -> surfaces actionable guidance in plan
    let plan = build_install_plan_with_engine_probe(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions::default(),
        |_| None,
    )
    .unwrap();
    assert_eq!(plan.engine, TargetEngine::Ollama);
    let missing = plan.missing_engine.as_ref().unwrap();
    assert!(!missing.auto_installable);
    assert!(missing.guidance.contains("ollama"));
    let preview = format_install_plan(&plan);
    assert!(preview.contains("llama3.2:latest"));
    assert!(preview.contains("missing"));

    // Pull via mock Ollama /api/pull emits progress and computes real memory/context
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DownloadProgress>();
    let outcome = pull_ollama_model(&client, &base, "llama3.2:latest", Some(tx))
        .await
        .unwrap();
    assert_eq!(outcome.total_bytes, 2_000_001_536);
    assert_eq!(outcome.actual_context, 131_072);
    assert!(outcome.actual_memory_gb > 2.0);
    assert_eq!(state.lock().unwrap().ollama_pulled, vec!["llama3.2:latest"]);

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    assert!(events.iter().any(|e| e.status == DownloadStatus::Pulling));
    assert!(events.iter().any(|e| e.status == DownloadStatus::Verifying));
    assert_eq!(events.last().unwrap().status, DownloadStatus::Completed);
}

#[tokio::test]
async fn resumable_chunked_download_checksum_and_mismatch_guard() {
    let tmp = TempDir::new().unwrap();
    let payload: Vec<u8> = (0..65536).map(|i| (i % 251) as u8).collect();
    let expected_sha = sha256_hex(&payload);
    let (base, state) = start_mock_hub(payload.clone(), vec![], vec![]).await;
    let cfg = HubConfig::with_base_url(&base, tmp.path());
    let client = hub_http_client(&cfg).unwrap();

    let dest_dir = tmp.path().join("models/Qwen/Qwen2.5-0.5B-Instruct-GGUF");
    std::fs::create_dir_all(&dest_dir).unwrap();
    let file_name = "qwen2.5-0.5b-instruct-q4_k_m.gguf";
    let part_path = dest_dir.join(format!("{file_name}.part"));
    // Simulate interrupted prior download with first 16 KiB already on disk.
    std::fs::write(&part_path, &payload[..16384]).unwrap();

    let files = vec![RepoFile {
        path: file_name.to_string(),
        size_bytes: payload.len() as u64,
        sha256: Some(expected_sha.clone()),
    }];

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DownloadProgress>();
    let outcome = download_hf_files(&client, &cfg, "Qwen/Qwen2.5-0.5B-Instruct-GGUF", "main", &files, &dest_dir, Some(tx))
        .await
        .unwrap();

    assert!(outcome.resumed);
    assert_eq!(outcome.total_bytes, payload.len() as u64);
    assert_eq!(std::fs::read(&outcome.dest_path).unwrap(), payload);
    assert!(!part_path.exists());
    assert!(
        state
            .lock()
            .unwrap()
            .range_requests
            .iter()
            .any(|(_, hdr)| hdr == "bytes=16384-")
    );

    let mut statuses = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        statuses.push(ev.status);
    }
    assert!(statuses.contains(&DownloadStatus::Resuming));
    assert!(statuses.contains(&DownloadStatus::Verifying));
    assert_eq!(statuses.last(), Some(&DownloadStatus::Completed));

    // Checksum mismatch removes corrupt `.part` and returns an error.
    let bad_dir = tmp.path().join("bad-checksum");
    let bad_files = vec![RepoFile {
        path: file_name.to_string(),
        size_bytes: payload.len() as u64,
        sha256: Some("0000000000000000000000000000000000000000000000000000000000000000".into()),
    }];
    let err = download_hf_files(
        &client,
        &cfg,
        "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
        "main",
        &bad_files,
        &bad_dir,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"));
    assert!(!bad_dir.join(format!("{file_name}.part")).exists());
    assert!(!bad_dir.join(file_name).exists());
}

#[test]
fn engine_install_never_clobbers_existing_managed_or_path_binary() {
    let tmp = TempDir::new().unwrap();
    let engines_dir = tmp.path().join("engines");
    let fake_archive = build_fake_llama_tar_gz(b"#!/bin/sh\necho new-release\n");
    let release = Release {
        assets: vec![
            ReleaseAsset {
                name: "llama-b9999-bin-macos-arm64.tar.gz".into(),
                browser_download_url: "https://example.invalid/macos.tar.gz".into(),
            },
            ReleaseAsset {
                name: "llama-b9999-bin-ubuntu-x64.tar.gz".into(),
                browser_download_url: "https://example.invalid/linux.tar.gz".into(),
            },
        ],
    };

    // 1. Existing binary on PATH -> must NOT install or clobber
    let path_bin = tmp.path().join("brew-bin/llama-server");
    std::fs::create_dir_all(path_bin.parent().unwrap()).unwrap();
    std::fs::write(&path_bin, b"#!/bin/sh\necho homebrew-existing\n").unwrap();
    let res_path = install_llama_cpp_no_clobber_with(
        &engines_dir,
        Some(path_bin.clone()),
        &release,
        "darwin",
        "arm64",
        |_| panic!("download_fn must not run when PATH binary exists"),
    )
    .unwrap();
    assert_eq!(
        res_path,
        EngineEnsureOutcome::AlreadyPresent {
            engine: TargetEngine::LlamaCpp,
            location: "PATH".into(),
            path: Some(path_bin.clone()),
        }
    );
    assert!(!engines_dir.join("llama-cpp/llama-server").exists());

    // 2. Missing everywhere -> installs cleanly
    let installed = install_llama_cpp_no_clobber_with(
        &engines_dir,
        None,
        &release,
        "darwin",
        "arm64",
        |_| Ok(fake_archive.clone()),
    )
    .unwrap();
    let managed_bin = engines_dir.join("llama-cpp/llama-server");
    assert_eq!(
        installed,
        EngineEnsureOutcome::Installed {
            engine: TargetEngine::LlamaCpp,
            path: managed_bin.clone(),
        }
    );
    assert!(managed_bin.exists());

    // 3. Managed binary already exists with custom sentinel -> never clobbered
    std::fs::write(&managed_bin, b"#!/bin/sh\n# user-pinned-binary\n").unwrap();
    let preserved = install_llama_cpp_no_clobber_with(
        &engines_dir,
        None,
        &release,
        "darwin",
        "arm64",
        |_| panic!("download_fn must not run when managed binary already exists"),
    )
    .unwrap();
    assert_eq!(
        preserved,
        EngineEnsureOutcome::AlreadyPresent {
            engine: TargetEngine::LlamaCpp,
            location: "managed".into(),
            path: Some(managed_bin.clone()),
        }
    );
    assert_eq!(
        std::fs::read(&managed_bin).unwrap(),
        b"#!/bin/sh\n# user-pinned-binary\n"
    );
}

#[tokio::test]
async fn end_to_end_resolve_plan_download_place_apply_and_verify() {
    let tmp = TempDir::new().unwrap();
    let gguf = vec![0x42u8; 32768];
    let (base, state) = start_mock_hub(gguf.clone(), vec![], vec![]).await;
    let cfg = HubConfig::with_base_url(&base, tmp.path());
    let client = hub_http_client(&cfg).unwrap();

    // Existing cluster has omlx + a llama_cpp backend pointing at our mock HTTP server.
    let cluster_path = sample_cluster(
        tmp.path(),
        &format!(
            "      omlx:\n        gateway_url: http://127.0.0.1:8000/v1\n        control_url: http://127.0.0.1:8000\n      llama_cpp:\n        kind: supervised\n        gateway_url: {base}/v1\n        control_url: {base}\n        command: llama-server --model {{model_id}} --port {{port}}\n        port: 8081\n"
        ),
    );
    let site = load_and_validate(&cluster_path).unwrap();

    // Pre-place an executable llama-server under cfg.engines_dir so ensure_engine never hits GitHub.
    let bin = cfg.engines_dir.join("llama-cpp/llama-server");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();

    let resolved = resolve_model(
        &client,
        &cfg,
        "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
        Some("Q4_K_M"),
        Some(TargetEngine::LlamaCpp),
    )
    .await
    .unwrap();

    let plan = build_install_plan_with_engine_probe(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions {
            target_host: Some("studio".into()),
            engine: Some(TargetEngine::LlamaCpp),
            model_name: Some("qwen-mini".into()),
            context: Some(16384),
            tier: Some("trivial".into()),
        },
        |_| Some(bin.clone()),
    )
    .unwrap();
    assert_eq!(plan.model_name, "qwen-mini");
    assert_eq!(plan.target_host, "studio");
    assert_eq!(plan.engine, TargetEngine::LlamaCpp);
    assert!(plan.missing_engine.is_none());
    assert!(plan
        .dest_path
        .ends_with("Qwen/Qwen2.5-0.5B-Instruct-GGUF/qwen2.5-0.5b-instruct-q4_k_m.gguf"));

    let eng = ensure_engine_installed(&client, &cfg, &plan, Some(&site))
        .await
        .unwrap();
    assert!(matches!(eng, EngineEnsureOutcome::AlreadyPresent { .. }));

    let dl = download_plan_weights(&client, &cfg, &plan, None)
        .await
        .unwrap();
    assert_eq!(dl.total_bytes, 32768);
    assert!(dl.dest_path.is_file());

    let apply_opts = ApplyOptions {
        render: true,
        rendered_dir: Some(tmp.path().join("rendered")),
        controller_url: Some(base.clone()),
        router_url: Some(base.clone()),
        supervised_port: None,
        engine_binary: Some(bin),
        start_supervised_if_no_controller: false,
        load_wait_ms: 5000,
    };
    let placement = place_and_apply(&cfg, &plan, &dl, &cluster_path, &apply_opts)
        .await
        .unwrap();
    assert!(placement.change.backup.is_some());
    assert!(placement.controller_reloaded);
    assert!(placement.router_reloaded);
    assert_eq!(placement.tier_added.as_deref(), Some("trivial"));
    assert!(tmp.path().join("rendered/litellm.yaml").exists());
    assert!(tmp.path().join("rendered/controller.json").exists());

    // Validate persisted cluster.yaml has model, placement, and tier.
    let updated = load_and_validate(&cluster_path).unwrap();
    let p0 = updated.placements("qwen-mini")[0];
    assert_eq!(p0.get("backend").and_then(|v| v.as_str()), Some("llama_cpp"));
    assert_eq!(p0.get("context").and_then(|v| v.as_u64()), Some(16384));
    assert_eq!(
        p0.get("model_id").and_then(|v| v.as_str()),
        Some(dl.dest_path.to_string_lossy().as_ref())
    );

    let verify = load_and_verify(&client, &plan, &placement, &updated, &apply_opts)
        .await
        .unwrap();
    assert!(verify.loaded);
    assert!(verify.completion_ok);
    assert_eq!(verify.response_preview.as_deref(), Some("OK"));
    let g = state.lock().unwrap();
    assert!(g.reloaded);
    assert_eq!(g.ensured_models, vec!["qwen-mini"]);
    assert_eq!(g.completion_requests.len(), 1);
}

#[tokio::test]
async fn place_adds_supervised_backend_without_clobbering_omlx_and_init_from_scratch_validates() {
    let tmp = TempDir::new().unwrap();
    let gguf = vec![0x55u8; 16384];
    let (base, _) = start_mock_hub(gguf, vec![], vec![]).await;
    let cfg = HubConfig::with_base_url(&base, tmp.path());
    let client = hub_http_client(&cfg).unwrap();

    // Cluster has ONLY omlx on studio (no llama_cpp backend yet).
    let cluster_path = sample_cluster(
        tmp.path(),
        "      omlx:\n        gateway_url: http://127.0.0.1:8000/v1\n        control_url: http://127.0.0.1:8000\n",
    );
    let site = load_and_validate(&cluster_path).unwrap();
    let bin = cfg.engines_dir.join("llama-cpp/llama-server");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();

    let resolved = resolve_model(
        &client,
        &cfg,
        "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
        Some("Q4_K_M"),
        Some(TargetEngine::LlamaCpp),
    )
    .await
    .unwrap();
    let plan = build_install_plan_with_engine_probe(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions::default(),
        |_| Some(bin.clone()),
    )
    .unwrap();
    let dl = download_plan_weights(&client, &cfg, &plan, None)
        .await
        .unwrap();

    let opts = ApplyOptions {
        render: true,
        rendered_dir: Some(tmp.path().join("rendered")),
        controller_url: None,
        router_url: None,
        supervised_port: Some(free_port()),
        engine_binary: Some(bin.clone()),
        start_supervised_if_no_controller: false,
        load_wait_ms: 2000,
    };
    let placed = place_and_apply(&cfg, &plan, &dl, &cluster_path, &opts)
        .await
        .unwrap();
    assert!(placed.host_backend_added);
    let updated = load_and_validate(&cluster_path).unwrap();
    assert!(
        updated.host_backend("studio", "omlx").is_some(),
        "existing omlx backend must not be clobbered"
    );
    assert!(updated.host_backend("studio", "llama_cpp").is_some());

    // Also verify init_minimal_cluster_for_plan creates a valid cluster.yaml from nothing.
    let blank_cluster = tmp.path().join("fresh/cluster.yaml");
    let mut plan_no_site = build_install_plan_with_engine_probe(
        &cfg,
        &resolved,
        None,
        &PlanOptions::default(),
        |_| Some(bin.clone()),
    )
    .unwrap();
    plan_no_site.estimated_memory_gb = 1.0;
    init_minimal_cluster_for_plan(&cfg, &plan_no_site, &blank_cluster, &opts).unwrap();
    let fresh_site = load_and_validate(&blank_cluster).unwrap();
    assert!(fresh_site.host_backend("primary", "llama_cpp").is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_model_get_preview_confirmation_and_yes_e2e() {
    let tmp = TempDir::new().unwrap();
    let gguf = vec![0x77u8; 8192];
    let (base, _) = start_mock_hub(gguf, vec![], vec![]).await;

    let models_dir = tmp.path().join("models");
    let engines_dir = tmp.path().join("engines");
    let cache_dir = tmp.path().join("cache");
    let bin = engines_dir.join("llama-cpp/llama-server");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();

    let cluster_path = sample_cluster(
        tmp.path(),
        &format!(
            "      omlx:\n        gateway_url: http://127.0.0.1:8000/v1\n        control_url: http://127.0.0.1:8000\n      llama_cpp:\n        kind: supervised\n        gateway_url: {base}/v1\n        control_url: {base}\n        command: llama-server --model {{model_id}} --port {{port}}\n        port: 8081\n"
        ),
    );
    let cuttle_bin = env!("CARGO_BIN_EXE_cuttle");

    // 1. --dry-run prints plan and downloads nothing
    let dry = Command::new(cuttle_bin)
        .args([
            "model",
            "get",
            "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
            "--dry-run",
            "--cluster",
            cluster_path.to_str().unwrap(),
        ])
        .env("HOME", tmp.path())
        .env("CUTTLE_HF_API_BASE", &base)
        .env("CUTTLE_HF_CDN_BASE", &base)
        .env("CUTTLE_MODELS_DIR", &models_dir)
        .env("CUTTLE_ENGINES_DIR", &engines_dir)
        .env("CUTTLE_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("Install plan for"));
    assert!(dry_out.contains("Q4_K_M"));
    assert!(!models_dir.exists());

    // 2. Without --yes on closed stdin -> refuses without modifying cluster or downloading
    let before = std::fs::read(&cluster_path).unwrap();
    let refused = Command::new(cuttle_bin)
        .args([
            "model",
            "get",
            "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
            "--cluster",
            cluster_path.to_str().unwrap(),
        ])
        .env("HOME", tmp.path())
        .env("CUTTLE_HF_API_BASE", &base)
        .env("CUTTLE_HF_CDN_BASE", &base)
        .env("CUTTLE_MODELS_DIR", &models_dir)
        .env("CUTTLE_ENGINES_DIR", &engines_dir)
        .env("CUTTLE_CACHE_DIR", &cache_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(std::fs::read(&cluster_path).unwrap(), before);
    assert!(!models_dir.exists());

    // 3. With --yes -> downloads, writes placement, verifies completion
    let yes_run = Command::new(cuttle_bin)
        .args([
            "model",
            "get",
            "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
            "--yes",
            "--tier",
            "trivial",
            "--cluster",
            cluster_path.to_str().unwrap(),
        ])
        .env("HOME", tmp.path())
        .env("CUTTLE_HF_API_BASE", &base)
        .env("CUTTLE_HF_CDN_BASE", &base)
        .env("CUTTLE_MODELS_DIR", &models_dir)
        .env("CUTTLE_ENGINES_DIR", &engines_dir)
        .env("CUTTLE_CACHE_DIR", &cache_dir)
        .env("CUTTLE_RUN_DIR", tmp.path().join("run"))
        .output()
        .unwrap();
    assert!(
        yes_run.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&yes_run.stdout),
        String::from_utf8_lossy(&yes_run.stderr)
    );
    let out_str = String::from_utf8_lossy(&yes_run.stdout);
    assert!(out_str.contains("verified:"));
    assert!(models_dir
        .join("Qwen/Qwen2.5-0.5B-Instruct-GGUF/qwen2.5-0.5b-instruct-q4_k_m.gguf")
        .is_file());
    let site = load_and_validate(&cluster_path).unwrap();
    assert!(site.models_map().unwrap().len() >= 2);

    // 4. Piping "n\n" cancels cleanly without touching cluster.yaml
    let before_n = std::fs::read(&cluster_path).unwrap();
    let mut child = Command::new(cuttle_bin)
        .args([
            "model",
            "get",
            "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
            "--name",
            "declined-model",
            "--cluster",
            cluster_path.to_str().unwrap(),
        ])
        .env("HOME", tmp.path())
        .env("CUTTLE_HF_API_BASE", &base)
        .env("CUTTLE_HF_CDN_BASE", &base)
        .env("CUTTLE_MODELS_DIR", &models_dir)
        .env("CUTTLE_ENGINES_DIR", &engines_dir)
        .env("CUTTLE_CACHE_DIR", &cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(b"n\n").unwrap();
    }
    let out_n = child.wait_with_output().unwrap();
    assert!(!out_n.status.success());
    assert!(String::from_utf8_lossy(&out_n.stdout).contains("cancelled."));
    assert_eq!(std::fs::read(&cluster_path).unwrap(), before_n);

    // 5. `cuttle model search` prints parsed catalog JSON
    let search_out = Command::new(cuttle_bin)
        .args(["model", "search", "qwen", "--json"])
        .env("HOME", tmp.path())
        .env("CUTTLE_HF_API_BASE", &base)
        .env("CUTTLE_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(search_out.status.success());
    let search_json: Value = serde_json::from_slice(&search_out.stdout).unwrap();
    assert!(search_json.as_array().unwrap().len() >= 2);
}

fn gguf_summary(id: &str, quant: &str, total_bytes: u64) -> HfModelSummary {
    HfModelSummary {
        id: id.to_string(),
        author: Some("test".to_string()),
        downloads: 100,
        likes: 1,
        tags: vec!["gguf".to_string()],
        library_name: Some("gguf".to_string()),
        pipeline_tag: Some("text-generation".to_string()),
        format: ModelFormat::Gguf,
        parameter_count: Some("14B".to_string()),
        parameters_raw: Some(14_000_000_000),
        is_moe: false,
        active_parameters: None,
        context_length: Some(32768),
        quant_variants: vec![GgufQuantVariant {
            quant: quant.to_string(),
            files: vec![RepoFile {
                path: format!("model-{}.gguf", quant.to_lowercase()),
                size_bytes: total_bytes,
                sha256: None,
            }],
            total_bytes,
            is_split: false,
        }],
        total_bytes: Some(total_bytes),
        files: vec![],
        release_date: None,
        from_cache: false,
    }
}

fn write_scoring_cluster(path: &Path, small_ceiling: f64) {
    std::fs::write(
        path,
        format!(
            r#"version: 2
name: scoring
gateway:
  port: 4100
  controller_port: 4101
  litellm_port: 4102
hosts:
  small_local:
    os: macos
    memory_gb: 8
    ceiling_gb: {small_ceiling}
    backend:
      llama_cpp:
        kind: supervised
        gateway_url: http://127.0.0.1:8081/v1
        control_url: http://127.0.0.1:8081
        command: llama-server --port 8081
        port: 8081
  big_remote:
    os: linux
    memory_gb: 128
    ceiling_gb: 110
    backend:
      llama_cpp:
        gateway_url: http://10.0.0.50:8081/v1
        control_url: http://10.0.0.50:8081
models:
  existing-model:
    memory_gb: 4
    placements:
      - host: small_local
        backend: llama_cpp
        model_id: existing-model
routing:
  tiers:
    trivial: [existing-model]
    normal: [existing-model]
    heavy: []
"#
        ),
    )
    .unwrap();
}

#[test]
fn host_scoring_prefers_a_fitting_host_over_a_local_one_that_cannot_hold_it() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("cluster.yaml");
    write_scoring_cluster(&path, 4.0);
    let site = load_and_validate(&path).unwrap();
    let summary = gguf_summary("test/Big-14B-GGUF", "Q4_K_M", 8_600_000_000);
    let resolved = resolved_from_summary("test/Big-14B-GGUF", &summary, Some("Q4_K_M")).unwrap();
    let cfg = HubConfig::with_base_url("http://127.0.0.1:1", tmp.path());
    let plan = build_install_plan(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions {
            target_host: None,
            engine: None,
            model_name: None,
            context: None,
            tier: None,
        },
    )
    .unwrap();
    assert_eq!(plan.target_host, "big_remote");
    assert!(!plan.target_host_is_local);

    // When both hosts fit, locality still wins the tie.
    write_scoring_cluster(&path, 110.0);
    let site = load_and_validate(&path).unwrap();
    let plan = build_install_plan(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions {
            target_host: None,
            engine: None,
            model_name: None,
            context: None,
            tier: None,
        },
    )
    .unwrap();
    assert_eq!(plan.target_host, "small_local");
    assert!(plan.target_host_is_local);
}

#[test]
fn inventory_prioritizes_a_compatible_backend_before_locality() {
    let site = cuttle::schema::Site::from_value(
        "cluster.yaml",
        serde_yaml_ng::from_str(
            r#"
hosts:
  local:
    os: linux
    memory_gb: 128
    backend: {ollama: {control_url: "http://127.0.0.1:11434"}}
  worker:
    os: linux
    memory_gb: 32
    agent_url: "http://10.0.0.2:8100"
    backend: {llama_cpp: {control_url: "http://127.0.0.1:8899"}}
"#,
        )
        .unwrap(),
    )
    .unwrap();
    let summary = gguf_summary("test/M-14B-GGUF", "Q4_K_M", 8_600_000_000);
    let model = resolved_from_summary("test/M-14B-GGUF", &summary, None).unwrap();
    let plan = build_install_plan(
        &HubConfig::default(),
        &model,
        Some(&site),
        &PlanOptions::default(),
    )
    .unwrap();
    assert_eq!(plan.target_host, "worker");
    assert!(!plan.target_host_is_local);
    assert!(plan.warnings.is_empty());
}

#[test]
fn inventory_uses_the_selected_numbered_backend_for_engine_checks() {
    let hosts = serde_yaml_ng::to_value(json!({
        "hosts": {"studio": {"os": "linux", "memory_gb": 32,
            "backend": {"lmstudio_2": {"control_url": "http://127.0.0.1:1456"}}
        }}
    })).unwrap();
    let site = cuttle::schema::Site::from_value("cluster.yaml", hosts).unwrap();
    let summary = gguf_summary("test/M-14B-GGUF", "Q4_K_M", 8_600_000_000);
    let model = resolved_from_summary("test/M-14B-GGUF", &summary, None).unwrap();
    let plan = build_install_plan_with_engine_probe(
        &HubConfig::default(), &model, Some(&site), &PlanOptions::default(), |_| None,
    ).unwrap();
    assert_eq!(plan.backend_key, "lmstudio_2");
    assert!(plan.missing_engine.is_none());
}

#[test]
fn inventory_small_starter_models_pass_the_same_preflight_as_apply() {
    for (capacity, billions, weight_bytes) in
        [(8.0, 1.5, 1_100_000_000), (16.0, 7.0, 4_700_000_000)]
    {
        let site = cuttle::schema::Site::from_value(
            "cluster.yaml",
            serde_yaml_ng::to_value(json!({
                "hosts": {"primary": {"os": "linux", "memory_gb": capacity, "backend": {}}},
                "routing": {"policy": {"headroom_gb": cuttle::fit::starter_headroom_gb(capacity)}}
            }))
            .unwrap(),
        )
        .unwrap();
        let id = format!("Qwen/Qwen2.5-{billions}B-Instruct-GGUF");
        let mut summary = gguf_summary(&id, "Q4_K_M", weight_bytes);
        summary.parameters_raw = Some((billions * 1e9) as u64);
        summary.context_length = Some(131072);
        let model = resolved_from_summary(&id, &summary, None).unwrap();
        let plan = build_install_plan(
            &HubConfig::default(),
            &model,
            Some(&site),
            &PlanOptions::default(),
        )
        .unwrap();
        cuttle::fit::preflight_check_placement(
            &site,
            &plan.model_name,
            &plan.target_host,
            &plan.backend_key,
            plan.estimated_memory_gb,
            Some(plan.context),
        )
        .unwrap();
    }
}

#[test]
fn inventory_reserves_headroom_before_downloading_even_when_weights_fit() {
    let site = cuttle::schema::Site::from_value(
        "cluster.yaml",
        serde_yaml_ng::from_str(
            r#"
hosts:
  local: {os: linux, memory_gb: 8, backend: {}}
routing:
  policy: {headroom_gb: 4}
"#,
        )
        .unwrap(),
    )
    .unwrap();
    let summary = gguf_summary("test/M-7B-GGUF", "Q4_K_M", 4_500_000_000);
    let model = resolved_from_summary("test/M-7B-GGUF", &summary, None).unwrap();
    let result = build_install_plan(
        &HubConfig::default(),
        &model,
        Some(&site),
        &PlanOptions::default(),
    );
    assert!(result.unwrap_err().to_string().contains("headroom"));
}

#[test]
fn inventory_automatic_quant_changes_files_together_and_respects_pins() {
    let site = cuttle::schema::Site::from_value(
        "cluster.yaml",
        serde_yaml_ng::from_str(
            r#"
hosts:
  local:
    os: linux
    memory_gb: 64
    gpu_backend: cuda
    gpu_vram_gb: 8
    backend: {llama_cpp: {control_url: "http://127.0.0.1:8081"}}
"#,
        )
        .unwrap(),
    )
    .unwrap();
    let mut summary = gguf_summary("test/M-14B-GGUF", "Q4_K_M", 8_600_000_000);
    summary
        .quant_variants
        .extend(gguf_summary("test/M-14B-GGUF", "Q3_K_M", 6_000_000_000).quant_variants);
    let model = resolved_from_summary("test/M-14B-GGUF", &summary, None).unwrap();
    let cfg = HubConfig::default();
    let opts = PlanOptions::default();
    assert!(build_install_plan(&cfg, &model, Some(&site), &opts).is_err());
    let plan =
        cuttle::model_get::build_auto_install_plan(&cfg, &model, Some(&site), &opts).unwrap();
    assert_eq!(plan.quant.as_deref(), Some("Q3_K_M"));
    assert_eq!(plan.download_bytes, 6_000_000_000);
    assert_eq!(plan.files[0].path, "model-q3_k_m.gguf");
    assert!(plan.dest_path.ends_with("model-q3_k_m.gguf"));
    assert!(plan.estimated_memory_gb <= 8.0);
}

#[test]
fn inventory_checks_engine_hardware_and_vram_for_all_hosts() {
    let site = cuttle::schema::Site::from_value(
        "cluster.yaml",
        serde_yaml_ng::from_str(
            r#"
hosts:
  local:
    os: linux
    chip: AMD Ryzen 9
    memory_gb: 128
    backend: {vllm: {control_url: "http://127.0.0.1:8000"}, omlx: {}}
  small:
    os: linux
    memory_gb: 128
    gpu_backend: cuda
    gpu_vram_gb: 8
    backend: {vllm: {control_url: "http://10.0.0.2:8000"}}
  worker:
    os: linux
    memory_gb: 64
    gpu_backend: cuda
    gpu_vram_gb: 24
    backend: {vllm: {control_url: "http://10.0.0.3:8000"}}
"#,
        )
        .unwrap(),
    )
    .unwrap();
    let summary = gguf_summary("test/M-14B-GGUF", "Q4_K_M", 8_600_000_000);
    let mut model = resolved_from_summary("test/M-14B-GGUF", &summary, None).unwrap();
    model.format = ModelFormat::Safetensors;
    let cfg = HubConfig::default();
    let plan = build_install_plan(&cfg, &model, Some(&site), &PlanOptions::default()).unwrap();
    assert_eq!(plan.target_host, "worker");
    assert_eq!(plan.host_ceiling_gb, Some(24.0));
    assert_eq!(plan.host_memory_gb, Some(64.0));
    let opts = PlanOptions {
        target_host: Some("small".into()),
        ..Default::default()
    };
    assert!(build_install_plan(&cfg, &model, Some(&site), &opts).is_err());
    model.format = ModelFormat::Mlx;
    assert!(build_install_plan(&cfg, &model, Some(&site), &PlanOptions::default()).is_err());
}

#[test]
fn plan_refuses_before_download_when_cluster_lacks_the_engine_backend() {
    let tmp = TempDir::new().unwrap();
    let path = sample_cluster(
        tmp.path(),
        "      omlx:\n        gateway_url: http://127.0.0.1:8000/v1\n        control_url: http://127.0.0.1:8000\n",
    );
    let site = load_and_validate(&path).unwrap();
    let summary = gguf_summary("test/Small-1B-GGUF", "Q4_K_M", 700_000_000);
    let resolved = resolved_from_summary("test/Small-1B-GGUF", &summary, Some("Q4_K_M")).unwrap();
    let cfg = HubConfig::with_base_url("http://127.0.0.1:1", tmp.path());
    let err = build_install_plan(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions {
            target_host: Some("studio".to_string()),
            engine: Some(TargetEngine::LmStudio),
            model_name: None,
            context: None,
            tier: None,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("lmstudio"), "unexpected error: {err}");
    assert!(err.contains("cluster.yaml"), "unexpected error: {err}");
}

#[test]
fn plan_refuses_before_download_when_the_model_exceeds_the_host_ceiling() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("cluster.yaml");
    std::fs::write(
        &path,
        r#"version: 2
name: tiny
gateway:
  port: 4110
  controller_port: 4111
  litellm_port: 4112
hosts:
  studio:
    os: macos
    memory_gb: 8
    ceiling_gb: 4
    backend:
      llama_cpp:
        kind: supervised
        gateway_url: http://127.0.0.1:8081/v1
        control_url: http://127.0.0.1:8081
        command: llama-server --port 8081
        port: 8081
models:
  existing-model:
    memory_gb: 2
    placements:
      - host: studio
        backend: llama_cpp
        model_id: existing-model
routing:
  tiers:
    trivial: [existing-model]
    normal: [existing-model]
    heavy: []
"#,
    )
    .unwrap();
    let site = load_and_validate(&path).unwrap();
    let summary = gguf_summary("test/Big-14B-GGUF", "Q4_K_M", 8_600_000_000);
    let resolved = resolved_from_summary("test/Big-14B-GGUF", &summary, Some("Q4_K_M")).unwrap();
    let cfg = HubConfig::with_base_url("http://127.0.0.1:1", tmp.path());
    let err = build_install_plan(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions {
            target_host: Some("studio".to_string()),
            engine: Some(TargetEngine::LlamaCpp),
            model_name: None,
            context: None,
            tier: None,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("ceiling"), "unexpected error: {err}");
}

// ---------------------------------------------------------------------------
// #104: remote model get over ssh
// ---------------------------------------------------------------------------

#[test]
fn remote_model_get_argv_round_trips_flags_with_proper_quoting() {
    use cuttle::model_get::remote_model_get_argv;

    // The calling coordinator has already confirmed the install.
    assert_eq!(
        remote_model_get_argv("Qwen/Qwen2.5-0.5B-Instruct-GGUF", None, None, None, None, None),
        vec![
            "cuttle",
            "model",
            "get",
            "'Qwen/Qwen2.5-0.5B-Instruct-GGUF'",
            "--yes"
        ]
    );

    // Every flag the user passed survives, in order, shell-quoted.
    let argv = remote_model_get_argv(
        "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
        Some("llama_cpp"),
        Some("Q4_K_M"),
        Some("my model"),
        Some(8192),
        Some("normal"),
    );
    assert_eq!(
        argv,
        vec![
            "cuttle",
            "model",
            "get",
            "'Qwen/Qwen2.5-0.5B-Instruct-GGUF'",
            "--engine 'llama_cpp'",
            "--quant 'Q4_K_M'",
            "--name 'my model'",
            "--context 8192",
            "--tier 'normal'",
            "--yes",
        ]
    );

    // Single quotes inside values are escaped so the remote shell cannot
    // inject: 'a' becomes '\'a\''.
    let argv = remote_model_get_argv("repo'id", None, None, Some("a'b"), None, None);
    assert!(
        argv.contains(&"--name 'a'\\''b'".to_string()),
        "{argv:?}"
    );
    assert_eq!(argv[3], "'repo'\\''id'");

    // A joined command line re-parses to the original arguments under a
    // POSIX shell (round-trip proof, no ssh involved).
    let joined = remote_model_get_argv(
        "o'repo/m'y",
        Some("llama_cpp"),
        Some("Q4_K_M"),
        Some("a b'c"),
        Some(4096),
        Some("heavy"),
    )
    .join(" ");
    let script = format!("printf '%s\\n' {joined}");
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(&script)
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let args: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        args,
        vec![
            "cuttle",
            "model",
            "get",
            "o'repo/m'y",
            "--engine",
            "llama_cpp",
            "--quant",
            "Q4_K_M",
            "--name",
            "a b'c",
            "--context",
            "4096",
            "--tier",
            "heavy",
            "--yes",
        ]
    );
}

#[test]
fn classify_preflight_maps_exit_codes_and_stderr_to_actionable_classes() {
    // #120: the preflight probe result classifies into distinct, actionable
    // failure classes; the ssh invocation is a thin shell around this seam.
    use cuttle::model_get::{classify_preflight, PreflightFailure};

    // ssh exit 255 -> host unreachable, naming the host and the fix.
    assert!(matches!(
        classify_preflight(Some(255), "ssh: connect to host port 22: Connection refused"),
        PreflightFailure::HostUnreachable
    ));
    let msg = PreflightFailure::HostUnreachable.message("gpu-box");
    assert!(msg.contains("gpu-box"), "{msg}");
    assert!(msg.contains("ssh gpu-box"), "{msg}");

    // Remote exit 127 -> remote cuttle missing.
    assert!(matches!(
        classify_preflight(Some(127), "sh: 1: cuttle: not found"),
        PreflightFailure::RemoteCuttleMissing
    ));

    // Any nonzero exit whose stderr says "command not found" -> remote cuttle
    // missing even without the 127 code.
    assert!(matches!(
        classify_preflight(
            Some(1),
            "bash: line 1: cuttle: command not found"
        ),
        PreflightFailure::RemoteCuttleMissing
    ));

    // The RemoteCuttleMissing message names the host and the install command
    // in the exact positional form `cuttle node install <host>`.
    let msg = PreflightFailure::RemoteCuttleMissing.message("gpu-box");
    assert!(msg.contains("gpu-box"), "{msg}");
    assert!(msg.contains("cuttle node install gpu-box"), "{msg}");

    // Other nonzero exits stay in the Other class and carry the code.
    assert!(matches!(
        classify_preflight(Some(254), "host key verification failed"),
        PreflightFailure::Other(254)
    ));
    let msg = PreflightFailure::Other(254).message("gpu-box");
    assert!(msg.contains("gpu-box"), "{msg}");
    assert!(msg.contains("254"), "{msg}");

    // Missing ssh binary is its own class with its own fix.
    let msg = PreflightFailure::SshMissing.message("gpu-box");
    assert!(msg.contains("ssh binary not found"), "{msg}");

    // Success (probe exit 0) never reaches the classifier — the caller only
    // classifies nonzero exits. A killed-by-signal probe (status None) is
    // Other, not a false "unreachable".
    assert!(matches!(classify_preflight(None, ""), PreflightFailure::Other(_)));
}

#[test]
fn model_get_target_host_decision_is_local_vs_remote_from_site_fixture() {
    // #104: cmd_model_get switches to ssh delivery when the resolved target
    // host is remote. The decision comes from the plan's target_host_is_local,
    // driven by a site fixture with one local and one remote host.
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("cluster.yaml");
    write_scoring_cluster(&path, 110.0);
    let site = load_and_validate(&path).unwrap();
    let summary = gguf_summary("test/Big-14B-GGUF", "Q4_K_M", 8_600_000_000);
    let resolved = resolved_from_summary("test/Big-14B-GGUF", &summary, Some("Q4_K_M")).unwrap();
    let cfg = HubConfig::with_base_url("http://127.0.0.1:1", tmp.path());

    // Explicit local host -> local path (unchanged).
    let plan = build_install_plan(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions {
            target_host: Some("small_local".to_string()),
            engine: None,
            model_name: None,
            context: None,
            tier: None,
        },
    )
    .unwrap();
    assert_eq!(plan.target_host, "small_local");
    assert!(plan.target_host_is_local);

    // Explicit remote host -> ssh delivery path.
    let plan = build_install_plan(
        &cfg,
        &resolved,
        Some(&site),
        &PlanOptions {
            target_host: Some("big_remote".to_string()),
            engine: None,
            model_name: None,
            context: None,
            tier: None,
        },
    )
    .unwrap();
    assert_eq!(plan.target_host, "big_remote");
    assert!(!plan.target_host_is_local);
}
