// Unit tests moved verbatim from the original `src/fit.rs` (issue #63).

    use super::*;
    use crate::router::telemetry::PersistedStats;
    use crate::schema::Site;
    use std::collections::{BTreeMap, HashMap};
    use std::path::PathBuf;
    use llmfit_core::hwprofile::{ProfileHardware, ProfileMatch, ProfileOrigin};
    use std::io::Cursor;

    #[test]
    fn inventory_cpu_model_is_never_a_gpu() {
        for chip in ["Intel Xeon", "AMD Ryzen 9", "Ampere Altra"] {
            let mut host = studio_host(None, None);
            host.os = "linux".into();
            host.chip = Some(chip.into());
            host.gpu_backend = None;
            host.unified_memory = None;
            let bw = resolve_host_bandwidth(&host);
            for engine in [None, Some("llama_cpp"), Some("omlx")] {
                let specs = build_system_specs(&host, &bw, engine);
                assert!(!specs.has_gpu, "{chip}: {specs:?}");
                assert!(specs.gpus.is_empty());
                assert_eq!(specs.gpu_name, None);
                assert_eq!(specs.total_gpu_vram_gb, None);
            }
        }
    }

    #[test]
    fn inventory_keeps_dedicated_vram_separate_and_limits_unified_memory() {
        let site = Site::from_value("test", serde_yaml_ng::from_str(r#"
hosts:
  gpu: {os: linux, chip: AMD Ryzen, cpu_cores: 8, gpu: NVIDIA RTX 4090, gpu_backend: cuda, memory_gb: 128, gpu_vram_gb: 24}
  mac: {os: macos, chip: Apple M3, memory_gb: 24, ceiling_gb: 18}
  unknown: {os: linux, gpu: NVIDIA RTX 4090, memory_gb: 128}
"#).unwrap()).unwrap();
        let specs = |name| {
            let host = host_spec_from_site(&site, name).unwrap();
            build_system_specs(&host, &resolve_host_bandwidth(&host), None)
        };
        let gpu = specs("gpu");
        assert_eq!(gpu.gpu_vram_gb, Some(24.0));
        assert_eq!(gpu.total_ram_gb, 128.0);
        assert_eq!(gpu.available_ram_gb, 128.0);
        let discrete = host_spec_from_site(&site, "gpu").unwrap();
        let fleet = recommend_fleet_fits("medium", 20.0, &[discrete], &HashMap::new());
        assert!(!fleet[0].fits, "20 GiB plus headroom exceeds dedicated VRAM");
        assert_eq!(gpu.total_cpu_cores, 8);
        assert!(!gpu.unified_memory);
        assert_eq!(specs("unknown").total_gpu_vram_gb, None);
        let mac = specs("mac");
        assert!(mac.unified_memory);
        assert_eq!(mac.gpus[0].vram_gb, Some(18.0));
    }

    #[test]
    fn inventory_ignores_invalid_and_operator_only_fingerprint_fields() {
        let mut host = serde_json::json!({"gpu": "existing", "unified_memory": false});
        merge_hardware(&mut host, &serde_json::json!({
            "gpu": "wrong", "gpu_backend": "cuda", "gpu_vram_gb": -1,
            "unified_memory": true, "cpu_cores": 0, "ceiling_gb": 999
        }));
        assert_eq!(host, serde_json::json!({
            "gpu": "existing", "unified_memory": false, "gpu_backend": "cuda"
        }));
    }

    fn studio_host(bw: Option<f64>, profile: Option<&str>) -> HostHardwareSpec {
        HostHardwareSpec {
            name: "studio".to_string(),
            os: "macos".to_string(),
            chip: Some("Apple M5 Ultra".to_string()),
            gpu: None,
            gpu_vram_gb: None,
            cpu_cores: None,
            memory_gb: 256.0,
            ceiling_gb: None,
            memory_bandwidth_gbps: bw,
            hardware_profile: profile.map(ToString::to_string),
            backends: vec!["omlx".to_string(), "llama_swap".to_string()],
            unified_memory: Some(true),
            gpu_backend: Some("metal".to_string()),
        }
    }

    fn framework_host() -> HostHardwareSpec {
        HostHardwareSpec {
            name: "framework".to_string(),
            os: "linux".to_string(),
            chip: Some("AMD Ryzen AI MAX+ 395".to_string()),
            gpu: Some("gfx1151".to_string()),
            gpu_vram_gb: None,
            cpu_cores: None,
            memory_gb: 124.0,
            ceiling_gb: Some(110.0),
            memory_bandwidth_gbps: None,
            hardware_profile: None,
            backends: vec!["vulkan".to_string(), "rocm".to_string(), "lmstudio".to_string()],
            unified_memory: Some(true),
            gpu_backend: Some("vulkan".to_string()),
        }
    }

    fn m5_ultra_profile() -> LoadedProfile {
        LoadedProfile {
            origin: ProfileOrigin::User(PathBuf::from("apple-m5-ultra-256gb.json")),
            profile: HardwareProfile {
                schema_version: 1,
                name: "apple-m5-ultra-256gb".to_string(),
                matcher: Some(ProfileMatch {
                    gpu_name_contains: "Apple M5 Ultra".to_string(),
                    unknown: BTreeMap::new(),
                }),
                hardware: ProfileHardware {
                    total_ram_gb: 256.0,
                    unified_memory: true,
                    gpu_memory_bandwidth_gbps: Some(992.0),
                    ddr_bandwidth_gbps: Some(992.0),
                    gpu_compute_tflops_fp16: None,
                    unknown: BTreeMap::new(),
                },
                estimation: None,
                calibration: Vec::new(),
                unknown: BTreeMap::new(),
            },
        }
    }

    fn test_qwen3_30b_a3b() -> LlmModel {
        LlmModel {
            name: "Qwen/Qwen3-30B-A3B".to_string(),
            provider: "Qwen".to_string(),
            parameter_count: "30.5B".to_string(),
            parameters_raw: Some(30_500_000_000),
            min_ram_gb: 18.0,
            recommended_ram_gb: 22.0,
            min_vram_gb: Some(18.0),
            quantization: "Q4_K_M".to_string(),
            context_length: 262_144,
            use_case: "General text generation".to_string(),
            is_moe: true,
            num_experts: Some(128),
            active_experts: Some(8),
            active_parameters: Some(3_300_000_000),
            release_date: Some("2025-07-01".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(32),
            num_key_value_heads: Some(4),
            num_hidden_layers: Some(48),
            head_dim: Some(128),
            attention_layout: None,
            license: Some("apache-2.0".to_string()),
            hidden_size: Some(2048),
            moe_intermediate_size: Some(768),
            vocab_size: Some(151_936),
            shared_expert_intermediate_size: None,
            architecture: Some("qwen3_moe".to_string()),
        }
    }

    fn test_dense_14b() -> LlmModel {
        LlmModel {
            name: "Qwen/Qwen2.5-14B-Instruct".to_string(),
            provider: "Qwen".to_string(),
            parameter_count: "14.8B".to_string(),
            parameters_raw: Some(14_800_000_000),
            min_ram_gb: 9.0,
            recommended_ram_gb: 12.0,
            min_vram_gb: Some(9.0),
            quantization: "Q4_K_M".to_string(),
            context_length: 131_072,
            use_case: "Coding".to_string(),
            is_moe: false,
            num_experts: None,
            active_experts: None,
            active_parameters: None,
            release_date: Some("2024-09-19".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(40),
            num_key_value_heads: Some(8),
            num_hidden_layers: Some(48),
            head_dim: Some(128),
            attention_layout: None,
            license: Some("apache-2.0".to_string()),
            hidden_size: Some(5120),
            moe_intermediate_size: None,
            vocab_size: Some(152_064),
            shared_expert_intermediate_size: None,
            architecture: Some("qwen2".to_string()),
        }
    }

    fn test_new_moe_2026() -> LlmModel {
        LlmModel {
            name: "ccore/Inkling-2-Mini-3D-Coder".to_string(),
            provider: "ccore".to_string(),
            parameter_count: "26.3B".to_string(),
            parameters_raw: Some(26_300_000_000),
            min_ram_gb: 10.3,
            recommended_ram_gb: 14.0,
            min_vram_gb: Some(10.3),
            quantization: "Q4_K_M".to_string(),
            context_length: 262_144,
            use_case: "Coding".to_string(),
            is_moe: true,
            num_experts: Some(128),
            active_experts: Some(8),
            active_parameters: Some(2_886_000_000),
            release_date: Some("2026-11-29".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(32),
            num_key_value_heads: Some(4),
            num_hidden_layers: Some(48),
            head_dim: Some(128),
            attention_layout: None,
            license: Some("apache-2.0".to_string()),
            hidden_size: Some(2048),
            moe_intermediate_size: Some(768),
            vocab_size: Some(151_936),
            shared_expert_intermediate_size: None,
            architecture: Some("qwen3_moe".to_string()),
        }
    }

    fn test_small_fast() -> LlmModel {
        LlmModel {
            name: "meta-llama/Llama-3.2-3B-Instruct".to_string(),
            provider: "meta-llama".to_string(),
            parameter_count: "3.2B".to_string(),
            parameters_raw: Some(3_200_000_000),
            min_ram_gb: 2.5,
            recommended_ram_gb: 4.0,
            min_vram_gb: Some(2.5),
            quantization: "Q4_K_M".to_string(),
            context_length: 131_072,
            use_case: "General text generation".to_string(),
            is_moe: false,
            num_experts: None,
            active_experts: None,
            active_parameters: None,
            release_date: Some("2024-09-25".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(24),
            num_key_value_heads: Some(8),
            num_hidden_layers: Some(28),
            head_dim: Some(128),
            attention_layout: None,
            license: None,
            hidden_size: Some(3072),
            moe_intermediate_size: None,
            vocab_size: Some(128_256),
            shared_expert_intermediate_size: None,
            architecture: Some("llama".to_string()),
        }
    }

    fn test_huge_200b() -> LlmModel {
        LlmModel {
            name: "tencent/Hy3".to_string(),
            provider: "tencent".to_string(),
            parameter_count: "298.8B".to_string(),
            parameters_raw: Some(298_800_000_000),
            min_ram_gb: 153.0,
            recommended_ram_gb: 185.0,
            min_vram_gb: Some(153.0),
            quantization: "Q4_K_M".to_string(),
            context_length: 262_144,
            use_case: "Reasoning".to_string(),
            is_moe: true,
            num_experts: Some(128),
            active_experts: Some(8),
            active_parameters: Some(18_000_000_000),
            release_date: Some("2026-08-01".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(64),
            num_key_value_heads: Some(8),
            num_hidden_layers: Some(64),
            head_dim: Some(128),
            attention_layout: None,
            license: None,
            hidden_size: Some(5120),
            moe_intermediate_size: Some(2048),
            vocab_size: Some(151_936),
            shared_expert_intermediate_size: None,
            architecture: Some("hunyuan".to_string()),
        }
    }

    #[test]
    fn critical_gate_m5_ultra_992_vs_fallback_153_6() {
        let catalog = vec![test_qwen3_30b_a3b()];

        // 1. Without a hardware profile or explicit memory_bandwidth_gbps, llmfit
        // returns generic 153.6 GB/s for "Apple M5 Ultra". The gate MUST refuse.
        let unverified = studio_host(None, None);
        let bw_fb = resolve_host_bandwidth_with_profiles(&unverified, &[]);
        assert!(bw_fb.is_fallback, "{bw_fb:?}");
        assert!(!bw_fb.verified);
        assert_eq!(bw_fb.gbps, Some(153.6));

        let req = EngineSelectionRequest {
            model_query: "Qwen/Qwen3-30B-A3B".to_string(),
            available_engines: vec!["omlx".to_string(), "llama_swap".to_string()],
            ..Default::default()
        };
        let refusal = rank_engines_with_catalog(&unverified, &req, &catalog, &[]).unwrap_err();
        assert!(refusal.reason.contains("153.6"), "{refusal}");
        assert_eq!(refusal.detected_fallback_gbps, Some(153.6));

        // 2. With the real 992 GB/s hardware profile, ranking succeeds and picks
        // the faster engine (`omlx` MLX over `llama_swap` GGUF) at realistic tok/s.
        let profiles = vec![m5_ultra_profile()];
        let verified_via_profile = studio_host(None, Some("apple-m5-ultra-256gb"));
        let bw_ok = resolve_host_bandwidth_with_profiles(&verified_via_profile, &profiles);
        assert!(bw_ok.verified);
        assert!(!bw_ok.is_fallback);
        assert_eq!(bw_ok.gbps, Some(992.0));

        let ranked = rank_engines_with_catalog(&verified_via_profile, &req, &catalog, &profiles)
            .expect("992 GB/s profile passes gate");
        assert_eq!(ranked.chosen.engine, "omlx");
        assert!(
            ranked.chosen.effective_tps.unwrap() > 100.0,
            "992 GB/s M5 Ultra should estimate >100 tok/s for 30B-A3B, got {:?}",
            ranked.chosen.effective_tps
        );
        assert!(ranked.summary_line.contains("llmfit estimate"));

        // 3. Explicit memory_bandwidth_gbps: 992.0 on host also satisfies the gate.
        let explicit_host = studio_host(Some(992.0), None);
        let ranked2 = rank_engines_with_catalog(&explicit_host, &req, &catalog, &[])
            .expect("explicit 992 GB/s passes gate");
        assert_eq!(ranked2.chosen.engine, "omlx");
    }

    #[test]
    fn engine_override_and_measured_tps_take_precedence() {
        let catalog = vec![test_qwen3_30b_a3b()];
        let profiles = vec![m5_ultra_profile()];
        let unverified = studio_host(None, None);

        // `--engine llama_swap` works even when host bandwidth is fallback.
        let override_req = EngineSelectionRequest {
            model_query: "Qwen/Qwen3-30B-A3B".to_string(),
            available_engines: vec!["omlx".to_string(), "llama_swap".to_string()],
            engine_override: Some("llama_swap".to_string()),
            ..Default::default()
        };
        let res = rank_engines_with_catalog(&unverified, &override_req, &catalog, &[])
            .expect("--engine override bypasses automatic ranking refusal");
        assert!(res.override_applied);
        assert_eq!(res.chosen.engine, "llama_swap");
        assert!(res.fallback_warning.is_some());

        // Measured tok/s overrides llmfit estimate when samples >= 3.
        let verified = studio_host(Some(992.0), None);
        let measured_req = EngineSelectionRequest {
            model_query: "Qwen/Qwen3-30B-A3B".to_string(),
            available_engines: vec!["omlx".to_string(), "llama_swap".to_string()],
            measured_samples: vec![
                MeasuredSample {
                    host: "studio".to_string(),
                    engine: "omlx".to_string(),
                    model: "Qwen/Qwen3-30B-A3B".to_string(),
                    tok_s: 134.0,
                    samples: 12,
                },
                MeasuredSample {
                    host: "studio".to_string(),
                    engine: "llama_swap".to_string(),
                    model: "Qwen/Qwen3-30B-A3B".to_string(),
                    tok_s: 190.0,
                    samples: 10,
                },
            ],
            ..Default::default()
        };
        let ranked = rank_engines_with_catalog(&verified, &measured_req, &catalog, &profiles).unwrap();
        assert_eq!(ranked.chosen.engine, "llama_swap");
        assert!(ranked.summary_line.contains("measured, n=10"));
    }

    #[test]
    fn strix_halo_gfx1151_vulkan_beats_rocm_and_lmstudio() {
        let catalog = vec![test_qwen3_30b_a3b()];
        let fw = framework_host();
        let bw = resolve_host_bandwidth_with_profiles(&fw, &[]);
        assert!(bw.verified, "{bw:?}");
        assert_eq!(bw.gbps, Some(256.0));

        let req = EngineSelectionRequest {
            model_query: "Qwen/Qwen3-30B-A3B".to_string(),
            available_engines: vec!["rocm".to_string(), "lmstudio".to_string(), "vulkan".to_string()],
            ..Default::default()
        };
        let ranked = rank_engines_with_catalog(&fw, &req, &catalog, &[]).unwrap();
        assert_eq!(ranked.chosen.engine, "vulkan");
        assert_eq!(ranked.candidates.last().unwrap().engine, "lmstudio");
    }

    #[test]
    fn uncatalogued_model_uses_gguf_audit_or_refuses_to_guess() {
        let empty_catalog: Vec<LlmModel> = Vec::new();
        let verified = studio_host(Some(992.0), None);
        let req_missing = EngineSelectionRequest {
            model_query: "Qwen4-35B-A3B".to_string(),
            available_engines: vec!["llama_swap".to_string()],
            ..Default::default()
        };
        let err = rank_engines_with_catalog(&verified, &req_missing, &empty_catalog, &[]).unwrap_err();
        assert!(err.reason.contains("refusing to guess"), "{err}");

        // Build a synthetic GGUF v3 header with qwen4exp, 256 experts / 8 active.
        let mut buf = Vec::new();
        let push_str = |out: &mut Vec<u8>, s: &str| {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        };
        buf.extend_from_slice(&GGUF_MAGIC.to_le_bytes());
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&2u64.to_le_bytes()); // tensor_count
        buf.extend_from_slice(&5u64.to_le_bytes()); // kv_count
        // KV 1: general.architecture = "qwen4exp"
        push_str(&mut buf, "general.architecture");
        buf.extend_from_slice(&8u32.to_le_bytes());
        push_str(&mut buf, "qwen4exp");
        // KV 2: qwen4exp.expert_count = 256
        push_str(&mut buf, "qwen4exp.expert_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&256u32.to_le_bytes());
        // KV 3: qwen4exp.expert_used_count = 8
        push_str(&mut buf, "qwen4exp.expert_used_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        // KV 4: qwen4exp.block_count = 40
        push_str(&mut buf, "qwen4exp.block_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&40u32.to_le_bytes());
        // KV 5: qwen4exp.context_length = 262144
        push_str(&mut buf, "qwen4exp.context_length");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&262_144u32.to_le_bytes());
        // Tensor 1: non-expert attention weights (2.0B)
        push_str(&mut buf, "blk.0.attn_q.weight");
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&2_000_000_000u64.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes()); // Q8_0
        buf.extend_from_slice(&0u64.to_le_bytes());
        // Tensor 2: routed experts (32.0B across 256 experts -> 1.0B active at 8/256)
        push_str(&mut buf, "blk.0.ffn_gate_exps.weight");
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&32_000_000_000u64.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes()); // Q8_0
        buf.extend_from_slice(&0u64.to_le_bytes());

        let summary = inspect_gguf_header(Cursor::new(buf), 1).unwrap();
        assert_eq!(summary.architecture.as_deref(), Some("qwen4exp"));
        assert!(summary.is_moe);
        assert_eq!(summary.expert_count, Some(256));
        assert_eq!(summary.expert_used_count, Some(8));
        assert_eq!(summary.total_parameters, 34_000_000_000);
        // 2B non-expert + (32B * 8 / 256 = 1B) = 3B active
        assert_eq!(summary.active_parameters, Some(3_000_000_000));

        let model = gguf_summary_to_llm_model(&summary, "Qwen4-35B-A3B");
        let req_gguf = EngineSelectionRequest {
            model_query: "Qwen4-35B-A3B".to_string(),
            explicit_model: Some(model.clone()),
            available_engines: vec!["llama_swap".to_string()],
            ..Default::default()
        };
        let ranked = rank_engines_with_catalog(&verified, &req_gguf, &empty_catalog, &[]).unwrap();
        assert_eq!(ranked.chosen.engine, "llama_swap");
        assert!(ranked.chosen.effective_tps.unwrap() > 50.0);

        let req_q4 = EngineSelectionRequest {
            model_query: "Qwen4-35B-A3B".to_string(),
            explicit_model: Some(model),
            available_engines: vec!["llama_swap".to_string()],
            quant_override: Some("Q4_K_M".to_string()),
            ..Default::default()
        };
        let ranked_q4 = rank_engines_with_catalog(&verified, &req_q4, &empty_catalog, &[]).unwrap();
        assert!(ranked_q4.chosen.effective_tps.unwrap() > 100.0);
    }

    #[test]
    fn multi_host_placement_and_tier_suggestion() {
        let yaml = r#"
version: 2
name: multi
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
      llama_swap: {gateway_url: "http://127.0.0.1:8080/v1"}
  framework:
    os: linux
    gpu: gfx1151
    memory_gb: 124
    ceiling_gb: 110
    backend:
      llama_swap: {gateway_url: "http://10.0.0.50:8080/v1"}
models:
  placeholder:
    memory_gb: 2
    placements: [{host: studio, backend: omlx, model_id: placeholder}]
routing:
  tiers: {trivial: [placeholder], normal: [placeholder], heavy: [placeholder]}
  policy: {headroom_gb: 8}
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
        let catalog = vec![test_small_fast(), test_qwen3_30b_a3b(), test_huge_200b()];

        // Small model -> fast (trivial)
        let small_rec = recommend_placement_with_catalog(
            &site,
            &EngineSelectionRequest {
                model_query: "Llama-3.2-3B-Instruct".to_string(),
                ..Default::default()
            },
            &catalog,
            &[],
        )
        .unwrap();
        let best_small = small_rec.recommended.unwrap();
        assert_eq!(best_small.host, "studio");
        assert_eq!(best_small.tier, SuggestedTier::Fast);
        assert_eq!(best_small.cluster_tier, "trivial");

        // 298B model (~153+ GB) -> exceeds framework 110 GB ceiling, lands on studio as Heavy
        let huge_rec = recommend_placement_with_catalog(
            &site,
            &EngineSelectionRequest {
                model_query: "tencent/Hy3".to_string(),
                ..Default::default()
            },
            &catalog,
            &[],
        )
        .unwrap();
        let best_huge = huge_rec.recommended.unwrap();
        assert_eq!(best_huge.host, "studio");
        assert_eq!(best_huge.tier, SuggestedTier::Heavy);
        assert_eq!(best_huge.cluster_tier, "heavy");
        assert!(
            huge_rec
                .skipped_hosts
                .iter()
                .any(|s| s.host == "framework" && s.reason.contains("TooTight")),
            "{:?}",
            huge_rec.skipped_hosts
        );
    }

    #[test]
    fn preflight_guard_catches_context_kv_oom_and_warm_standby_overrun() {
        let catalog = vec![test_dense_14b()];
        let yaml = r#"
version: 2
name: oom-guard
hosts:
  worker:
    os: linux
    gpu: gfx1151
    memory_gb: 124
    ceiling_gb: 110
    backend:
      llama_swap: {gateway_url: "http://10.0.0.50:8080/v1"}
models:
  giant-ctx:
    memory_gb: 96
    warm_standby: true
    placements:
      - host: worker
        backend: llama_swap
        model_id: Qwen2.5-14B-Instruct
        model_file: /models/m.gguf
        context: 131072
  standby-two:
    memory_gb: 25
    warm_standby: true
    placements:
      - host: worker
        backend: llama_swap
        model_id: standby-two
        model_file: /models/s2.gguf
routing:
  tiers: {normal: [giant-ctx, standby-two]}
  policy:
    headroom_gb: 8
    warm_standby:
      budget_gb: 100
      models: [giant-ctx, standby-two]
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
        let report = preflight_check_site_with_catalog(&site, None, &catalog);
        assert!(!report.ok);
        assert!(
            report.errors.iter().any(|e| e.contains("TooTight") && e.contains("giant-ctx")),
            "expected KV-cache TooTight error, got {:?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("warm-standby overrun") && e.contains("worker")),
            "expected warm-standby overrun error, got {:?}",
            report.errors
        );
    }

    #[test]
    fn fleet_audit_surfaces_moe_upgrade_and_gates_fallback_hosts() {
        let catalog = vec![test_dense_14b(), test_new_moe_2026()];
        let yaml = r#"
version: 2
name: audit
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
  unverified:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8001/v1"}
models:
  legacy-14b:
    memory_gb: 12.0
    placements:
      - host: studio
        backend: omlx
        model_id: Qwen2.5-14B-Instruct
      - host: unverified
        backend: omlx
        model_id: Qwen2.5-14B-Instruct
routing:
  tiers: {normal: [legacy-14b]}
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
        let report = audit_fleet_with_catalog(&site, &catalog, &[], None);

        assert!(
            report
                .skipped_hosts
                .iter()
                .any(|s| s.host == "unverified" && s.is_fallback_bandwidth),
            "{:?}",
            report.skipped_hosts
        );
        assert!(
            report.suggestions.iter().any(|s| {
                s.host == "studio"
                    && s.candidate_name == "ccore/Inkling-2-Mini-3D-Coder"
                    && s.candidate_is_moe
                    && s.candidate_tps > s.current_tps
            }),
            "expected MoE upgrade suggestion, got {:?}",
            report.suggestions
        );
    }

    // Issue #91: audit upgrade suggestions must never present roofline
    // tok/s as measured. Without samples every figure carries the roofline
    // label; with >= DEFAULT_MIN_MEASURED_SAMPLES the current model's figure
    // is the measured one, labelled separately — never blended.
    #[test]
    fn fleet_audit_labels_roofline_tps_and_prefers_measured_samples() {
        let catalog = vec![test_dense_14b(), test_new_moe_2026()];
        let yaml = r#"
version: 2
name: audit
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
models:
  legacy-14b:
    memory_gb: 12.0
    placements:
      - host: studio
        backend: omlx
        model_id: Qwen2.5-14B-Instruct
routing:
  tiers: {normal: [legacy-14b]}
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();

        // No samples: every tok/s figure is labelled as a roofline estimate.
        let report = audit_fleet_with_catalog(&site, &catalog, &[], None);
        let s = report
            .suggestions
            .iter()
            .find(|s| s.host == "studio")
            .expect("expected an upgrade suggestion");
        assert!(s.reason.contains("(roofline)"), "reason: {}", s.reason);
        assert!(!s.reason.contains("measured"), "reason: {}", s.reason);

        // >= 3 samples for the current model/host: measured wins and is
        // labelled '(measured, n=4)'; the candidate stays roofline-labelled.
        let mut stats = PersistedStats::default();
        let mut ns = crate::router::telemetry::NodeHistoricStats::default();
        for _ in 0..4 {
            ns.record_completion(1000.0, 134, Some(1.0), Some(40.0), Some(100), Some(0));
        }
        stats
            .models
            .entry("legacy-14b".to_string())
            .or_default()
            .insert("studio".to_string(), ns);
        let report2 = audit_fleet_with_catalog(&site, &catalog, &[], Some(&stats));
        let s2 = report2
            .suggestions
            .iter()
            .find(|s| s.host == "studio")
            .expect("expected an upgrade suggestion");
        assert!(
            s2.reason.contains("(measured, n=4)"),
            "reason: {}",
            s2.reason
        );
        assert!(s2.reason.contains("(roofline)"), "reason: {}", s2.reason);
        assert!(
            s2.reason.contains("134"),
            "measured figure must appear: {}",
            s2.reason
        );
    }

    #[test]
    fn day1_priors_prefer_measured_and_skip_fallback_hosts() {
        let catalog = vec![test_qwen3_30b_a3b()];
        let yaml = r#"
version: 2
name: priors
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
  fallback-mac:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8001/v1"}
models:
  qwen3-moe:
    memory_gb: 20
    placements:
      - host: studio
        backend: omlx
        model_id: Qwen/Qwen3-30B-A3B
      - host: fallback-mac
        backend: omlx
        model_id: Qwen/Qwen3-30B-A3B
routing:
  tiers: {normal: [qwen3-moe]}
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();

        // Day-1 unmeasured: studio gets llmfit estimate, fallback-mac is skipped.
        let priors = day1_tps_priors_with_catalog(&site, None, 3, &catalog, &[]);
        let studio_est = priors.iter().find(|p| p.host == "studio").unwrap();
        assert!(
            matches!(studio_est.status, TpsPriorStatus::Estimated { .. }),
            "{studio_est:?}"
        );
        assert!(studio_est.summary.contains("llmfit estimate"));

        let fb = priors.iter().find(|p| p.host == "fallback-mac").unwrap();
        assert!(
            matches!(fb.status, TpsPriorStatus::SkippedFallback { .. }),
            "{fb:?}"
        );

        // Once telemetry has >=3 samples, measured overrides Day-1 estimate.
        let mut stats = PersistedStats::default();
        let mut ns = crate::router::telemetry::NodeHistoricStats::default();
        for _ in 0..4 {
            ns.record_completion(1000.0, 134, Some(1.0), Some(40.0), Some(100), Some(0));
        }
        stats
            .models
            .entry("qwen3-moe".to_string())
            .or_default()
            .insert("studio".to_string(), ns);

        let priors2 = day1_tps_priors_with_catalog(&site, Some(&stats), 3, &catalog, &[]);
        let studio_meas = priors2.iter().find(|p| p.host == "studio").unwrap();
        assert!(
            matches!(studio_meas.status, TpsPriorStatus::Measured { samples: 4, .. }),
            "{studio_meas:?}"
        );
        assert!(studio_meas.summary.contains("measured, n=4"));
    }

    #[test]
    fn config_json_mla_hybrid_kv_estimate_avoids_gqa_overestimate() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        let cfg = serde_json::json!({
            "text_config": {
                "num_hidden_layers": 45,
                "kv_lora_rank": 512,
                "qk_rope_head_dim": 0,
                "layer_types": [
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention"
                ]
            }
        });
        std::fs::write(&cfg_path, serde_json::to_string(&cfg).unwrap()).unwrap();
        // 11 DSA layers * 512 * 2 bytes = 11264 B/tok -> at 262144 ctx = 2.75 GB
        let kv_256k = estimate_kv_cache_gb_from_config(&cfg_path, 262_144).unwrap();
        assert!(kv_256k > 2.5 && kv_256k < 3.0, "got {kv_256k}");
    }

    // ------------------------------------------------------------------
    // Fleet catalog fit recommendations (#64)
    // ------------------------------------------------------------------

    fn fleet_fit_host(name: &str, memory_gb: f64, ceiling_gb: Option<f64>) -> HostHardwareSpec {
        HostHardwareSpec {
            name: name.to_string(),
            os: "macos".to_string(),
            chip: None,
            gpu: None,
            gpu_vram_gb: None,
            cpu_cores: None,
            memory_gb,
            ceiling_gb,
            memory_bandwidth_gbps: None,
            hardware_profile: None,
            backends: vec!["omlx".to_string()],
            unified_memory: Some(true),
            gpu_backend: None,
        }
    }

    #[test]
    fn fleet_fits_rank_hosts_by_free_memory_and_name_gb_shortfall() {
        // studio (256 GB) has room; mini (12 GB) cannot hold 8 GB + 8 GB headroom.
        let hosts = vec![
            fleet_fit_host("mini", 12.0, None),
            fleet_fit_host("studio", 256.0, None),
        ];
        let recs = recommend_fleet_fits("glm-test-model", 8.0, &hosts, &HashMap::new());
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].host, "studio", "free memory descending puts studio first");
        assert!(recs[0].fits);
        assert_eq!(recs[1].host, "mini");
        assert!(!recs[1].fits);
        // Skip reason must name the GB numbers: 8 GB model + 8 GB headroom,
        // 12 GB usable, short by 4 GB.
        assert!(recs[1].reason.contains("short by 4.0 GB"), "got: {}", recs[1].reason);
        assert!(recs[1].reason.contains("12.0 GB"), "got: {}", recs[1].reason);
    }

    #[test]
    fn fleet_fits_use_first_tier_the_host_models_already_serve() {
        let hosts = vec![fleet_fit_host("studio", 256.0, None)];
        let mut tiers = HashMap::new();
        tiers.insert("studio".to_string(), vec!["mid".to_string(), "heavy".to_string()]);
        let recs = recommend_fleet_fits("glm-test-model", 8.0, &hosts, &tiers);
        assert_eq!(recs[0].tier, "mid");
        // Host with no tier entry keeps an empty tier rather than an invented one.
        let mut tiers2 = HashMap::new();
        tiers2.insert("other".to_string(), vec!["fast".to_string()]);
        let recs2 = recommend_fleet_fits("glm-test-model", 8.0, &hosts, &tiers2);
        assert_eq!(recs2[0].tier, "");
    }

    #[test]
    fn fleet_fits_fill_context_from_family_defaults_when_llmfit_has_no_row() {
        // `qwen9-999b-fictional` is not in llmfit's catalog but classifies as
        // the Qwen family, whose defaults claim a 262144 context floor.
        let hosts = vec![fleet_fit_host("studio", 256.0, None)];
        let recs = recommend_fleet_fits("qwen9-999b-fictional", 8.0, &hosts, &HashMap::new());
        assert!(
            recs[0].reason.contains("262144"),
            "family context missing from reason: {}",
            recs[0].reason
        );
        assert!(recs[0].reason.contains("family default"));
    }

    #[test]
    fn fleet_fits_invent_no_context_for_unknown_ids() {
        let hosts = vec![fleet_fit_host("studio", 256.0, None)];
        let recs = recommend_fleet_fits("totally-unnamed-gguf", 8.0, &hosts, &HashMap::new());
        assert!(recs[0].fits);
        assert!(
            !recs[0].reason.contains("ctx") && !recs[0].reason.contains("family"),
            "invented capability claim: {}",
            recs[0].reason
        );
    }
