use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

fn cuttle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cuttle")
}

fn example(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name)
        .join("cluster.yaml")
}

#[test]
fn cli_version_and_no_args_help() {
    let ver = Command::new(cuttle_bin()).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains("cuttle"));

    let bare = Command::new(cuttle_bin()).output().unwrap();
    assert!(bare.status.success());
    assert!(String::from_utf8_lossy(&bare.stdout).contains("quick start:"));
}

#[test]
fn cli_validate_render_and_dry_run() {
    let ex = example("single-mac");
    let val = Command::new(cuttle_bin())
        .args(["validate", ex.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(val.status.success());
    assert!(String::from_utf8_lossy(&val.stdout).contains("OK"));

    let out = TempDir::new().unwrap();
    let ren = Command::new(cuttle_bin())
        .args(["render", ex.to_str().unwrap(), "--out", out.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(ren.status.success());
    assert!(out.path().join("litellm.yaml").exists());
    assert!(out.path().join("controller.json").exists());

    // up --dry-run on isolated temp cluster
    let dry = Command::new(cuttle_bin())
        .args(["up", "--dry-run", "--cluster", ex.to_str().unwrap()])
        .env("HOME", out.path())
        .env("CUTTLE_RUN_DIR", out.path().join("run"))
        .current_dir(out.path())
        .output()
        .unwrap();
    assert!(dry.status.success());
    assert!(String::from_utf8_lossy(&dry.stdout).contains("cuttle-controller"));
    assert!(!out.path().join("rendered").exists());
}

#[test]
fn cli_skills_install_prompt_and_harness_dry_run() {
    let sk = Command::new(cuttle_bin())
        .args(["skills", "list"])
        .output()
        .unwrap();
    assert!(sk.status.success());
    assert!(String::from_utf8_lossy(&sk.stdout).contains("cuttle-setup"));

    let pr = Command::new(cuttle_bin())
        .arg("install-prompt")
        .output()
        .unwrap();
    assert!(pr.status.success());
    assert!(String::from_utf8_lossy(&pr.stdout).contains("x-served-model"));

    let tmp = TempDir::new().unwrap();
    let ex = example("single-mac");
    let har = Command::new(cuttle_bin())
        .args([
            "harness",
            "install",
            "pi",
            "--site",
            ex.to_str().unwrap(),
            "--pi-agent-dir",
            tmp.path().to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(har.status.success());
    assert!(String::from_utf8_lossy(&har.stdout).contains("cuttle/auto"));
    assert!(!tmp.path().join("cuttle-router.json").exists());
}
