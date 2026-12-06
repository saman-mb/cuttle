use cuttle::vitals::{
    aggregate_cluster_vitals, parse_macos_ioaccelerator, parse_nvidia_smi, parse_remote_kv_vitals,
    NodeVitals,
};
use std::process::Command;

#[test]
fn parses_macos_ioaccelerator_and_nvidia_smi() {
    let ioreg_sample = r#"
      "PerformanceStatistics" = {"In use system memory (driver)"=0,"Alloc system memory"=7273611264,"Renderer Utilization %"=14,"Device Utilization %"=42,"In use system memory"=2860433408}
      "model" = "Apple M5 Ultra"
    "#;
    let mac = parse_macos_ioaccelerator(ioreg_sample);
    assert_eq!(mac.model.as_deref(), Some("Apple M5 Ultra"));
    assert_eq!(mac.util_pct, Some(42.0));
    assert_eq!(mac.mem_used_bytes, Some(2860433408));

    let nv_sample = "NVIDIA GeForce RTX 4090, 78, 18432, 24576, 67, 340.5\n";
    let nv = parse_nvidia_smi(nv_sample).expect("nvidia sample");
    assert_eq!(nv.name.as_deref(), Some("NVIDIA GeForce RTX 4090"));
    assert_eq!(nv.util_pct, Some(78.0));
    assert_eq!(nv.temp_c, Some(67.0));
    assert_eq!(nv.power_w, Some(340.5));
}

#[test]
fn parses_remote_kv_amd_unified_apu_and_aggregates_cluster() {
    let kv = "\
OS=linux
CPU_CORES=32
LOAD_1M=1.42
CPU_PCT=24.5
MEM_TOTAL_KB=130622992
MEM_AVAIL_KB=95000000
SWAP_TOTAL_KB=8388608
SWAP_FREE_KB=8388608
UPTIME_S=86400
GPU_PCT=65
VRAM_USED=475062272
VRAM_TOTAL=536870912
GTT_USED=18569569280
GTT_TOTAL=133143986176
TEMP_MC=54000
PWR_UW=88500000
";
    let mut framework = parse_remote_kv_vitals("framework", kv);
    framework.chip = Some("gfx1151".into());
    assert!(framework.online);
    assert_eq!(framework.cpu_cores, Some(32));
    assert_eq!(framework.gpu_util_pct, Some(65.0));
    assert_eq!(framework.gpu_temp_c, Some(54.0));
    assert_eq!(framework.gpu_power_w, Some(88.5));
    // Unified Strix Halo combines VRAM + GTT
    assert!(framework.gpu_mem_total_gb.unwrap() > 120.0);
    assert!(framework.gpu_mem_used_gb.unwrap() > 16.0);

    let studio = NodeVitals {
        host: "studio".into(),
        os: "macos".into(),
        chip: Some("Apple M5 Ultra".into()),
        online: true,
        source: "local".into(),
        cpu_pct: Some(15.5),
        mem_used_gb: Some(72.0),
        mem_total_gb: Some(256.0),
        gpu_util_pct: Some(35.0),
        gpu_mem_used_gb: Some(50.0),
        gpu_mem_total_gb: Some(256.0),
        gpu_power_w: Some(45.0),
        ..Default::default()
    };
    let offline = NodeVitals {
        host: "mini".into(),
        os: "macos".into(),
        online: false,
        mem_total_gb: Some(16.0),
        ..Default::default()
    };

    let cluster = aggregate_cluster_vitals(&[studio, framework, offline]);
    assert_eq!(cluster.nodes_total, 3);
    assert_eq!(cluster.nodes_online, 2);
    assert_eq!(cluster.avg_cpu_pct, Some(20.0));
    assert_eq!(cluster.avg_gpu_pct, Some(50.0));
    assert_eq!(cluster.max_gpu_pct, Some(65.0));
    assert_eq!(cluster.total_gpu_power_w, Some(133.5));
}

#[test]
fn gateway_cli_print_outputs_ui_and_docs_urls() {
    let dir = tempfile::tempdir().unwrap();
    let site = dir.path().join("cluster.yaml");
    std::fs::write(
        &site,
        "version: 2\nname: test\ngateway:\n  port: 4123\nhosts: {}\nmodels: {}\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_cuttle");
    let out_ui = Command::new(bin)
        .args(["gateway", "--print", "--cluster"])
        .arg(&site)
        .output()
        .unwrap();
    assert!(out_ui.status.success());
    let s1 = String::from_utf8_lossy(&out_ui.stdout);
    assert!(s1.contains("http://127.0.0.1:4123/ui/"), "got: {s1}");
    assert!(s1.contains("http://127.0.0.1:4123/v1"), "got: {s1}");

    let out_docs = Command::new(bin)
        .args(["gateway", "--print", "--docs", "--cluster"])
        .arg(&site)
        .output()
        .unwrap();
    assert!(out_docs.status.success());
    let s2 = String::from_utf8_lossy(&out_docs.stdout);
    assert!(s2.contains("http://127.0.0.1:4123/docs"), "got: {s2}");
}

#[tokio::test]
async fn dashboard_cli_starts_reuses_and_stops_cleanly() {
    let home = tempfile::tempdir().unwrap();
    let site = home.path().join("cluster.yaml");
    std::fs::write(
        &site,
        "version: 2\nname: test\ngateway:\n  port: 14123\n  controller_port: 18123\nhosts: {}\nmodels: {}\n",
    )
    .unwrap();

    // Find an unused ephemeral port then release it cleanly before launching dashboard
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let bin = env!("CARGO_BIN_EXE_cuttle");
    let first = Command::new(bin)
        .env("HOME", home.path())
        .args(["dashboard", "--no-open", "--site"])
        .arg(&site)
        .args(["--port", &port.to_string()])
        .output()
        .unwrap();
    let stdout1 = String::from_utf8_lossy(&first.stdout);
    let stderr1 = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "first failed: {stdout1} {stderr1}");
    assert!(
        stdout1.contains(&format!("http://127.0.0.1:{port}")),
        "got: {stdout1}"
    );

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap();
    let resp = client
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    // Second invocation reuses the running dashboard instance cleanly
    let second = Command::new(bin)
        .env("HOME", home.path())
        .args(["dashboard", "--no-open", "--site"])
        .arg(&site)
        .args(["--port", &port.to_string()])
        .output()
        .unwrap();
    assert!(second.status.success());

    // --stop terminates the background process cleanly
    let stopped = Command::new(bin)
        .env("HOME", home.path())
        .args(["dashboard", "--stop"])
        .output()
        .unwrap();
    assert!(stopped.status.success());
    let stop_out = String::from_utf8_lossy(&stopped.stdout);
    assert!(stop_out.contains("stopped cuttle-dashboard"), "got: {stop_out}");
}
