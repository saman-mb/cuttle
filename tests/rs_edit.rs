use cuttle::cluster_edit::{add_host, add_model, remove_model, set_tier, split_gateway_url};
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
