use cuttle::render::{
    render_all, render_controller, render_litellm, render_llama_swap, render_pi,
};
use cuttle::schema::{load_and_validate, load_site, validate_site};
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashSet;
use std::path::PathBuf;
use tempfile::TempDir;

fn example(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name)
        .join("cluster.yaml")
}

#[test]
fn memory_fit_is_rejected() {
    let mut site = load_site(example("mac-plus-strix-halo")).unwrap();
    if let Some(root) = site.raw.as_mapping_mut() {
        let models = root
            .get_mut(YamlValue::from("models"))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        let m = models
            .get_mut(YamlValue::from("glm-5.3-flash"))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        m.insert(YamlValue::from("memory_gb"), YamlValue::from(999));
    }
    let errs = validate_site(&site);
    assert!(errs.iter().any(|e| e.contains("exceeds host")));
}

#[test]
fn render_litellm_matches_python_contract() {
    let site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let config = render_litellm(&site).unwrap();
    let model_list = config["model_list"].as_array().unwrap();
    let names: HashSet<&str> = model_list
        .iter()
        .filter_map(|e| e["model_name"].as_str())
        .collect();
    assert!(names.contains("qwen4-35b"));
    assert!(names.contains("inkling-2-mini"));
    assert!(names.contains("cloud-qwen4-max"));

    let qwen4: Vec<_> = model_list
        .iter()
        .filter(|e| e["model_name"].as_str() == Some("qwen4-35b"))
        .collect();
    assert_eq!(qwen4.len(), 2);

    let fallbacks = config["litellm_settings"]["fallbacks"].as_array().unwrap();
    assert!(fallbacks
        .iter()
        .any(|item| *item == serde_json::json!({"qwen4-35b": ["glm-5.3-flash", "cloud-glm-5.3"]})));
}

#[test]
fn render_llama_swap_matches_python_contract() {
    let site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let doc = render_llama_swap(&site, "framework").unwrap().unwrap();
    let models = doc["models"].as_object().unwrap();
    assert!(models.contains_key("qwen4-35b"));
    assert!(models.contains_key("inkling-2-mini"));
    assert!(models.contains_key("muse-glimmer"));
    assert!(models["qwen4-35b"]["cmd"]
        .as_str()
        .unwrap()
        .contains("--spec-type draft-mtp"));
    assert!(doc["groups"]["embeddings"]["persistent"].as_bool() == Some(true));
}

#[test]
fn render_controller_and_pi_match_python_contract() {
    let site = load_and_validate(example("single-mac")).unwrap();
    let ctl = render_controller(&site).unwrap();
    assert_eq!(ctl["idle_minutes"].as_f64(), Some(15.0));
    assert!(ctl["models"].as_object().unwrap().contains_key("qwen4-35b"));

    let pi = render_pi(&site);
    let gw_models = pi["providers"]["gateway"]["models"].as_array().unwrap();
    assert!(gw_models.iter().any(|m| m["id"].as_str() == Some("qwen4-35b")));
}

#[test]
fn render_all_examples_succeeds() {
    let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples");
    for entry in std::fs::read_dir(&examples_dir).unwrap() {
        let cluster = entry.unwrap().path().join("cluster.yaml");
        if !cluster.exists() {
            continue;
        }
        let site = load_and_validate(&cluster).unwrap();
        let out = TempDir::new().unwrap();
        let written = render_all(&site, out.path()).unwrap();
        assert!(out.path().join("litellm.yaml").exists());
        assert!(out.path().join("controller.json").exists());
        assert!(written.len() >= 4);
    }
}
