use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
};
fn step(home: &std::path::Path, action: &str, data: Value) -> Result<Value, String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .args(["swarm", action, "--run", "abc"])
        .env("HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(data.to_string().as_bytes());
    let out = child.wait_with_output().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(serde_json::from_slice(&out.stdout).unwrap())
}
#[test]
fn restarted_queue_recovers_one_worker_without_blocking_others() {
    let temp = tempfile::tempdir().unwrap();
    let run = |a, d| step(temp.path(), a, d).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::create_dir(temp.path().join(name)).unwrap();
    }
    let initial = json!({"pool":"pool/local-worker-speed","slots":2,"tasks":[
 {"id":"a","task":"write A","cwd":"a"},{"id":"b","task":"write B","cwd":"b"},{"id":"c","task":"verify","cwd":"c","after":["a"]}]});
    run("start", initial.clone());
    assert!(step(temp.path(), "start", initial).is_err());
    assert!(step(temp.path(), "claim", json!({"id":"c"})).is_err());
    run("claim", json!({"id":"a"}));
    run("started", json!({"id":"a","worker":"1"}));
    assert!(step(temp.path(), "claim", json!({"id":"a"})).is_err());
    assert!(step(temp.path(), "retry", json!({"id":"a"})).is_err());
    let x = run("ended", json!({"worker":"1","success":false}));
    assert_eq!(x["ready"], json!(["b"]));
    assert_eq!(x["complete"], false);
    run("retry", json!({"id":"a","evidence":"partial captured"}));
    run("claim", json!({"id":"a"}));
    run("started", json!({"id":"a","worker":"2"}));
    run("ended", json!({"worker":"1","success":false}));
    assert!(step(temp.path(), "verify", json!({"id":"a","evidence":"x"})).is_err());
    run("ended", json!({"worker":"2","success":true}));
    let x = run(
        "verify",
        json!({"id":"a","evidence":"diff and tests passed"}),
    );
    assert_eq!(x["ready"], json!(["b", "c"]));
    assert_eq!(run("pause", json!({}))["ready"], json!([]));
    assert_eq!(run("resume", json!({}))["ready"], json!(["b", "c"]));
    assert_eq!(run("status", json!({}))["complete"], false);
}

#[test]
fn excludes_alias_writers_and_refuses_untrusted_or_ambiguous_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let run = |a, d| step(temp.path(), a, d);
    let mut spec = json!({"pool":"remote","slots":2,"tasks":[
        {"id":"one","task":"edit","cwd":"."},{"id":"two","task":"edit","cwd":"./."}]});
    assert!(run("start", spec.clone()).is_err());
    spec["pool"] = json!("pool/local-worker");
    run("start", spec).unwrap();
    let launching = run("claim", json!({"id":"one"})).unwrap();
    assert_eq!(launching["ready"], json!([]));
    assert!(run("retry", json!({"id":"one","evidence":"no acknowledgement"})).is_err());
    assert!(run("block", json!({"id":"one","evidence":"unknown owner"})).is_err());
    run("started", json!({"id":"one","worker":"w1"})).unwrap();
    assert!(run("claim", json!({"id":"two"})).is_err());
    run("ended", json!({"worker":"w1","success":true})).unwrap();
    assert!(run("verify", json!({"id":"one","evidence":""})).is_err());
    let result = run("verify", json!({"id":"one","evidence":"test passed"})).unwrap();
    assert_eq!(result["ready"], json!(["two"]));
}
