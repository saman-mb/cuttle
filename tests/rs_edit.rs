use cuttle::cluster_edit::{add_host, add_model, remove_model, set_local_only, set_tier, split_gateway_url};
use cuttle::schema::{load_and_validate, load_site, validate_site};
use std::path::PathBuf;
use tempfile::TempDir;

fn fixture() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples/ollama-only/cluster.yaml");
    let path = dir.path().join("cluster.yaml");
    std::fs::copy(&src, &path).unwrap();
    (dir, path)
}

#[test]
fn gateway_url_split_accepts_pasted_engine_urls() {
    assert_eq!(
        split_gateway_url("http://10.0.0.50:8080"),
        ("http://10.0.0.50:8080/v1".into(), "http://10.0.0.50:8080".into())
    );
    assert_eq!(
        split_gateway_url("http://10.0.0.50:8080/v1"),
        ("http://10.0.0.50:8080/v1".into(), "http://10.0.0.50:8080".into())
    );
    assert_eq!(
        split_gateway_url("http://10.0.0.9:11434/"),
        ("http://10.0.0.9:11434/v1".into(), "http://10.0.0.9:11434".into())
    );
}

#[test]
fn host_add_then_model_add_produces_a_valid_cluster() {
    let (_dir, path) = fixture();
    add_host(
        &path,
        "worker",
        "linux",
        124.0,
        Some(110.0),
        "llama_swap",
        "http://10.0.0.50:8080",
        Some("llama-swap"),
        Some("llama-server"),
        None,
        None,
        None,
        None,
    )
    .unwrap();

    let change = add_model(
        &path,
        "qwen4-35b",
        "worker",
        "llama_swap",
        "qwen4-35b",
        Some(34.0),
        Some(262_144),
        Some("/models/qwen4-35b.gguf"),
        false,
    )
    .unwrap();
    assert!(change.backup.is_some(), "must back up before writing");

    let site = load_and_validate(&path).unwrap();
    let backend = site.host_backend("worker", "llama_swap").unwrap();
    assert_eq!(
        backend.get("gateway_url").unwrap().as_str(),
        Some("http://10.0.0.50:8080/v1")
    );
    let placement = site
        .placements("qwen4-35b")
        .into_iter()
        .find(|p| p.get("host").and_then(|v| v.as_str()) == Some("worker"))
        .unwrap();
    assert_eq!(placement.get("context").unwrap().as_u64(), Some(262_144));
    assert_eq!(
        placement.get("model_file").unwrap().as_str(),
        Some("/models/qwen4-35b.gguf")
    );
}

#[test]
fn invalid_edits_are_refused_and_the_file_is_untouched() {
    let (_dir, path) = fixture();
    let before = std::fs::read(&path).unwrap();

    let err = add_model(
        &path,
        "ghost",
        "nowhere",
        "omlx",
        "ghost-model",
        Some(18.0),
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown host/backend"), "{err}");

    let err = add_model(
        &path,
        "toobig",
        "primary",
        "ollama",
        "toobig:latest",
        Some(999.0),
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("refusing to write"), "{err}");

    let after = std::fs::read(&path).unwrap();
    assert_eq!(before, after, "a refused edit must not write");
    assert!(
        !std::path::Path::new(&path)
            .parent()
            .unwrap()
            .read_dir()
            .unwrap()
            .any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".bak.")),
        "a refused edit must not create a backup"
    );
}

#[test]
fn tier_add_and_remove_stay_valid_and_trim_on_model_removal() {
    let (_dir, path) = fixture();
    set_tier(&path, "normal", "llama3.2", true).unwrap();
    let site = load_site(&path).unwrap();
    let normal: Vec<&str> = site
        .routing_map()
        .unwrap()
        .get("tiers")
        .unwrap()
        .as_mapping()
        .unwrap()
        .get("normal")
        .unwrap()
        .as_sequence()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(normal.contains(&"llama3.2"));

    set_tier(&path, "normal", "llama3.2", false).unwrap();
    remove_model(&path, "qwen4-coder").unwrap();

    let site = load_and_validate(&path).unwrap();
    assert!(validate_site(&site).is_empty());
    let tiers = site
        .routing_map()
        .unwrap()
        .get("tiers")
        .unwrap()
        .as_mapping()
        .unwrap()
        .clone();
    for (_, members) in tiers {
        for member in members.as_sequence().unwrap() {
            assert_ne!(
                member.as_str(),
                Some("qwen4-coder"),
                "tiers must not reference a removed model"
            );
        }
    }
}

#[test]
fn duplicate_backend_placement_is_replaced_not_stacked() {
    let (_dir, path) = fixture();
    add_model(
        &path,
        "llama3.2",
        "primary",
        "ollama",
        "llama3.2:latest",
        Some(4.0),
        Some(131_072),
        None,
        false,
    )
    .unwrap();
    let site = load_site(&path).unwrap();
    let placements = site.placements("llama3.2");
    assert_eq!(placements.len(), 1, "same host/backend must not duplicate");
    assert_eq!(
        placements[0].get("context").unwrap().as_u64(),
        Some(131_072)
    );
}

fn rich_cluster() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cluster.yaml");
    std::fs::write(
        &path,
        r#"version: 2
name: rich
gateway:
  port: 4000

hosts:
  worker:
    os: linux
    memory_gb: 124
    ceiling_gb: 110
    backend:
      llama_swap:
        gateway_url: http://10.0.0.50:8080/v1
        control_url: http://10.0.0.50:8080
        launcher: toolbox run -c llama llama-server
        max_parallel: 2
        api_key: llama-swap

models:
  llama3.2:
    memory_gb: 3
    placements:
      - {host: worker, backend: llama_swap, model_id: llama3.2, context: 131072,
         model_file: /models/llama3.2.gguf, flags: {spec-type: draft-mtp}}
  nomic-embed:
    memory_gb: 0.14
    embedding: true
    placements:
      - {host: worker, backend: llama_swap, model_id: nomic-embed-text,
         model_file: /models/nomic.gguf}

routing:
  tiers:
    trivial: [llama3.2]
    normal: [llama3.2]
  policy:
    wait_ms:
      default: 5000
      llama3.2: 60000
"#,
    )
    .unwrap();
    (dir, path)
}

#[test]
fn re_adding_a_host_keeps_the_rest_of_its_backend() {
    let (_dir, path) = rich_cluster();
    add_host(
        &path,
        "worker",
        "linux",
        128.0,
        None,
        "llama_swap",
        "http://10.0.0.50:9090",
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .unwrap();

    let site = load_and_validate(&path).unwrap();
    let backend = site.host_backend("worker", "llama_swap").unwrap();
    assert_eq!(
        backend.get("gateway_url").unwrap().as_str(),
        Some("http://10.0.0.50:9090/v1"),
        "the URL must update"
    );
    assert_eq!(
        backend.get("launcher").unwrap().as_str(),
        Some("toolbox run -c llama llama-server"),
        "an unmentioned launcher must survive"
    );
    assert_eq!(backend.get("max_parallel").unwrap().as_u64(), Some(2));
    assert_eq!(
        backend.get("api_key").unwrap().as_str(),
        Some("llama-swap")
    );
    assert_eq!(
        site.hosts_map().unwrap().get("worker").unwrap()["memory_gb"]
            .as_f64(),
        Some(128.0)
    );
}

#[test]
fn re_adding_a_placement_keeps_context_and_flags() {
    let (_dir, path) = rich_cluster();
    add_model(
        &path,
        "llama3.2",
        "worker",
        "llama_swap",
        "llama3.2",
        Some(4.0),
        None,
        None,
        false,
    )
    .unwrap();

    let site = load_and_validate(&path).unwrap();
    let placement = site.placements("llama3.2")[0];
    assert_eq!(
        placement.get("context").unwrap().as_u64(),
        Some(131_072),
        "context must survive an edit that does not mention it"
    );
    assert_eq!(
        placement.get("flags").and_then(|f| f.get("spec-type")).and_then(|v| v.as_str()),
        Some("draft-mtp"),
        "engine flags must survive"
    );
    assert_eq!(
        placement.get("model_file").unwrap().as_str(),
        Some("/models/llama3.2.gguf"),
        "an unmentioned model_file must survive"
    );
}

#[test]
fn removing_a_model_prunes_its_wait_ms_entry() {
    let (_dir, path) = rich_cluster();
    remove_model(&path, "llama3.2").unwrap();
    let site = load_and_validate(&path).unwrap();
    let wait_ms = site
        .routing_map()
        .unwrap()
        .get("policy")
        .and_then(|p| p.get("wait_ms"))
        .unwrap();
    assert!(
        wait_ms.get("llama3.2").is_none(),
        "a removed model must not keep a wait_ms entry"
    );
    assert!(wait_ms.get("default").is_some(), "unrelated entries stay");
}

#[test]
fn tier_add_refuses_an_embedding_model() {
    let (_dir, path) = rich_cluster();
    let err = set_tier(&path, "normal", "nomic-embed", true).unwrap_err();
    assert!(err.to_string().contains("embedding"), "{err}");
}

#[test]
fn backups_are_pruned_to_the_newest_five() {
    let (_dir, path) = rich_cluster();
    for i in 0..7 {
        add_model(
            &path,
            &format!("m{i}"),
            "worker",
            "llama_swap",
            &format!("m{i}"),
            Some(2.0),
            None,
            Some("/models/m.gguf"),
            false,
        )
        .unwrap();
    }
    let backups: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".bak."))
        .collect();
    assert_eq!(
        backups.len(),
        5,
        "expected a bounded backup set, got {backups:?}"
    );
}

#[test]
fn model_add_keeps_model_level_memory_when_the_model_already_exists() {
    let (_dir, path) = fixture();
    // llama3.2 exists in the ollama-only fixture with model-level memory_gb: 3.
    add_model(
        &path,
        "llama3.2",
        "primary",
        "ollama",
        "llama3.2:latest",
        Some(24.0),
        None,
        None,
        false,
    )
    .unwrap();
    let site = load_and_validate(&path).unwrap();
    let model = site
        .models_map()
        .unwrap()
        .get("llama3.2")
        .unwrap()
        .clone();
    assert_eq!(
        model.get("memory_gb").unwrap().as_f64(),
        Some(3.0),
        "re-adding a placement must not clobber the model-level memory_gb"
    );
    let placement = site.placements("llama3.2")[0].clone();
    assert_eq!(
        placement.get("memory_gb").unwrap().as_f64(),
        Some(24.0),
        "the requested memory must land on the placement being added"
    );
}

#[test]
fn model_add_refuses_a_nonexistent_local_model_file() {
    let (_dir, path) = fixture();
    let before = std::fs::read(&path).unwrap();
    let err = add_model(
        &path,
        "ghost",
        "primary",
        "ollama",
        "ghost:latest",
        Some(4.0),
        None,
        Some("/nonexistent/ghost.gguf"),
        false,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ghost"), "error must name the model: {msg}");
    assert!(
        msg.contains("/nonexistent/ghost.gguf"),
        "error must name the full path: {msg}"
    );
    let after = std::fs::read(&path).unwrap();
    assert_eq!(before, after, "a refused edit must not write");
}

#[test]
fn model_add_accepts_an_existing_local_model_file() {
    let (dir, path) = fixture();
    let gguf = dir.path().join("real.gguf");
    std::fs::write(&gguf, b"not really a gguf").unwrap();
    let change = add_model(
        &path,
        "localgguf",
        "primary",
        "ollama",
        "localgguf:latest",
        Some(4.0),
        None,
        Some(gguf.to_str().unwrap()),
        false,
    )
    .unwrap();
    assert_eq!(
        change.model_file_note, None,
        "a verified local file carries no note"
    );
    let site = load_and_validate(&path).unwrap();
    let placement = site.placements("localgguf")[0].clone();
    assert_eq!(
        placement.get("model_file").unwrap().as_str(),
        gguf.to_str()
    );
}

#[test]
fn model_add_returns_a_not_verified_note_for_a_remote_model_file() {
    let (_dir, path) = rich_cluster();
    let change = add_model(
        &path,
        "farmodel",
        "worker",
        "llama_swap",
        "farmodel",
        Some(2.0),
        None,
        Some("/models/farmodel.gguf"),
        false,
    )
    .unwrap();
    let note = change
        .model_file_note
        .expect("remote hosts must yield a not-verified note");
    assert!(note.contains("/models/farmodel.gguf"), "{note}");
    assert!(note.contains("worker"), "{note}");
    assert!(
        note.to_lowercase().contains("not verified"),
        "{note}"
    );
}

#[test]
fn local_only_toggle_round_trips_and_refuses_an_all_cloud_cluster() {
    let (_dir, path) = rich_cluster();
    let change = set_local_only(&path, true).unwrap();
    assert!(change.summary.contains("local-only"));
    let site = load_and_validate(&path).unwrap();
    assert_eq!(
        site.gateway_map().unwrap().get("local_only").unwrap().as_bool(),
        Some(true)
    );
    set_local_only(&path, false).unwrap();
    let site = load_and_validate(&path).unwrap();
    assert_eq!(
        site.gateway_map().unwrap().get("local_only").unwrap().as_bool(),
        Some(false)
    );

    // The cloud-only starter can serve nothing locally; the toggle must refuse.
    let cloud_only = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples/cloud-only/cluster.yaml");
    let tmp = TempDir::new().unwrap();
    let copy = tmp.path().join("cluster.yaml");
    std::fs::copy(&cloud_only, &copy).unwrap();
    let err = set_local_only(&copy, true).unwrap_err();
    assert!(err.to_string().contains("no local models"), "{err}");
}
