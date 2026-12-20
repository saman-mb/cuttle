//! Model resolution, Hugging Face search & catalog, resumable weight downloads,
//! safe engine installation, cluster placement, and completion verification.
//!
//! Used by both `cuttle model get <id>` (#7) and the TUI HF model browser (#27).

mod apply;
mod disk_scan;
mod download;
mod hub;
pub mod install;
mod join;
mod plan;
mod quant;
mod types;

pub use apply::*;
pub use disk_scan::*;
pub use download::*;
pub use hub::*;
pub use join::*;
pub use plan::*;
pub use quant::*;
pub use types::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use crate::model_families::Family;
    use crate::schema::Site;

    #[test]
    fn gguf_quant_extraction_handles_shards_subdirs_and_mmproj() {
        assert_eq!(
            extract_gguf_quant("qwen2.5-0.5b-instruct-q4_k_m.gguf").as_deref(),
            Some("Q4_K_M")
        );
        assert_eq!(
            extract_gguf_quant("Qwen3-30B-A3B-UD-Q4_K_XL-00001-of-00003.gguf").as_deref(),
            Some("UD-Q4_K_XL")
        );
        assert_eq!(
            extract_gguf_quant("Q4_K_M/gemma-2-9b-it-00002-of-00002.gguf").as_deref(),
            Some("Q4_K_M")
        );
        assert_eq!(
            extract_gguf_quant("Meta-Llama-3.1-8B.IQ4_XS.gguf").as_deref(),
            Some("IQ4_XS")
        );
        assert_eq!(
            extract_gguf_quant("model-fp16.gguf").as_deref(),
            Some("FP16")
        );
        assert!(is_mmproj_file("mmproj-model-f16.gguf"));
        assert!(is_mmproj_file("sub/mmproj-BF16.gguf"));
        assert!(!is_mmproj_file("qwen2.5-7b-q4_k_m.gguf"));
    }

    #[test]
    fn gguf_variants_merge_shards_and_exclude_mmproj() {
        let files = vec![
            RepoFile {
                path: "mmproj-model-f16.gguf".into(),
                size_bytes: 500,
                sha256: None,
            },
            RepoFile {
                path: "model-Q4_K_M-00002-of-00002.gguf".into(),
                size_bytes: 2000,
                sha256: Some("b".into()),
            },
            RepoFile {
                path: "model-Q4_K_M-00001-of-00002.gguf".into(),
                size_bytes: 3000,
                sha256: Some("a".into()),
            },
            RepoFile {
                path: "model-Q8_0.gguf".into(),
                size_bytes: 8000,
                sha256: Some("c".into()),
            },
        ];
        let variants = parse_gguf_variants(&files);
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0].quant, "Q4_K_M");
        assert!(variants[0].is_split);
        assert_eq!(variants[0].total_bytes, 5000);
        assert_eq!(
            variants[0].files[0].path,
            "model-Q4_K_M-00001-of-00002.gguf"
        );
        assert_eq!(variants[1].quant, "Q8_0");
        assert!(!variants[1].is_split);
    }

    #[test]
    fn ollama_tag_normalization_distinguishes_hf_repos() {
        assert_eq!(
            normalize_ollama_tag("llama3.2:latest").as_deref(),
            Some("llama3.2:latest")
        );
        assert_eq!(
            normalize_ollama_tag("ollama:qwen2.5:7b").as_deref(),
            Some("qwen2.5:7b")
        );
        assert_eq!(
            normalize_ollama_tag("library/llama3.2").as_deref(),
            Some("llama3.2:latest")
        );
        assert_eq!(normalize_ollama_tag("Qwen/Qwen2.5-7B-Instruct-GGUF"), None);
        assert_eq!(
            normalize_ollama_tag("Qwen/Qwen2.5-7B-Instruct-GGUF:Q4_K_M"),
            None
        );
    }

    #[test]
    fn safe_rel_path_rejects_traversal() {
        assert!(validate_safe_rel_path("../secret.gguf").is_err());
        assert!(validate_safe_rel_path("/etc/passwd").is_err());
        assert!(validate_safe_rel_path("Q4_K_M/model.gguf").is_ok());
    }

    // ------------------------------------------------------------------
    // On-disk model scan (#76): dry-run adoption of local weights.
    // ------------------------------------------------------------------

    fn scan_tmpdir(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "cuttle-disk-scan-{tag}-{process}-{n}",
            process = std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// Site with a single tiny host (0.001 GB ceiling) for fit-gate tests.
    fn tiny_host_site(models: Option<&str>) -> Site {
        let models_block = models
            .map(|m| format!("models:\n{m}\n"))
            .unwrap_or_default();
        let yaml = format!(
            "hosts:\n  tiny:\n    os: macos\n    memory_gb: 0.001\n{models_block}"
        );
        Site::from_value(
            "scan-test.yaml",
            serde_yaml_ng::from_str(&yaml).expect("test site yaml"),
        )
        .expect("test site")
    }

    #[test]
    fn disk_scan_adds_known_family_from_hf_cache() {
        let base = scan_tmpdir("add");
        let hf = base.join("hub");
        let snap = hf.join("models--TestOrg--qwen3-4b-GGUF/snapshots/abc123");
        fs::create_dir_all(&snap).unwrap();
        fs::write(snap.join("qwen3-4b-Q4_K_M.gguf"), vec![0u8; 512 * 1024]).unwrap();
        let roots = DiskScanRoots {
            hf_hub: hf,
            ..DiskScanRoots::default()
        };
        let site = tiny_host_site(None);
        let cands = scan_disk_models_with_roots(&site, &roots);
        assert_eq!(cands.len(), 1);
        let c = &cands[0];
        assert_eq!(c.model_id, "TestOrg/qwen3-4b-GGUF");
        assert_eq!(c.family, Family::Qwen);
        assert_eq!(c.context, Some(262144));
        assert!(matches!(c.verdict, ScanVerdict::Add { .. }), "{:?}", c.verdict);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_scan_skips_unknown_family() {
        let base = scan_tmpdir("unknown");
        let hf = base.join("hub");
        let snap = hf.join("models--anon--mystery-weights/snapshots/abc123");
        fs::create_dir_all(&snap).unwrap();
        fs::write(snap.join("model-Q4_K_M.gguf"), vec![0u8; 1024]).unwrap();
        let roots = DiskScanRoots {
            hf_hub: hf,
            ..DiskScanRoots::default()
        };
        let site = tiny_host_site(None);
        let cands = scan_disk_models_with_roots(&site, &roots);
        assert_eq!(cands.len(), 1);
        let c = &cands[0];
        assert_eq!(c.family, Family::Unknown);
        match &c.verdict {
            ScanVerdict::Skip { reason } => {
                assert_eq!(reason, "unknown family; no context to assume");
            }
            other => panic!("expected Skip, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_scan_skips_already_registered_id() {
        let base = scan_tmpdir("registered");
        let omlx = base.join("omlx-models");
        let model_dir = omlx.join("bonsai-27b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors"), vec![0u8; 1024]).unwrap();
        let roots = DiskScanRoots {
            omlx_models: omlx,
            ..DiskScanRoots::default()
        };
        let site = tiny_host_site(Some("  bonsai-27b:\n    memory_gb: 20"));
        let cands = scan_disk_models_with_roots(&site, &roots);
        assert_eq!(cands.len(), 1);
        match &cands[0].verdict {
            ScanVerdict::Skip { reason } => assert_eq!(reason, "already registered"),
            other => panic!("expected Skip, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_scan_skips_unfit_model_naming_gb() {
        let base = scan_tmpdir("unfit");
        let omlx = base.join("omlx-models");
        let model_dir = omlx.join("qwen3-70b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors"), vec![0u8; 4 * 1024 * 1024]).unwrap();
        let roots = DiskScanRoots {
            omlx_models: omlx,
            ..DiskScanRoots::default()
        };
        let site = tiny_host_site(None);
        let cands = scan_disk_models_with_roots(&site, &roots);
        assert_eq!(cands.len(), 1);
        match &cands[0].verdict {
            ScanVerdict::Skip { reason } => {
                assert!(reason.contains("GB"), "reason must name GB: {reason}");
                assert!(reason.contains("needs"), "reason must name need: {reason}");
            }
            other => panic!("expected Skip, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_scan_render_header_lines_and_footer() {
        let cands = vec![
            DiskScanCandidate {
                path: "/x".into(),
                model_id: "qwen3-4b".into(),
                family: Family::Qwen,
                context: Some(262144),
                verdict: ScanVerdict::Add {
                    reason: "fits 'tiny'".into(),
                },
            },
            DiskScanCandidate {
                path: "/y".into(),
                model_id: "mystery".into(),
                family: Family::Unknown,
                context: None,
                verdict: ScanVerdict::Skip {
                    reason: "unknown family; no context to assume".into(),
                },
            },
        ];
        let out = render_disk_scan(&cands);
        println!("{out}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "2 candidate(s): 1 add, 1 skip");
        assert_eq!(lines[1], "add  qwen3-4b  (Qwen, ctx 262144)");
        assert_eq!(lines[2], "skip mystery  (unknown family; no context to assume)");
        assert_eq!(lines[3], "remote hosts not scanned");
    }
}
