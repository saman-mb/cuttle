//! Worker-local model pulls. The request names an engine in the enrolled slice.
//! It cannot supply a URL, filesystem path, engine command or credentials.
use anyhow::{bail, ensure, Context, Result};
use axum::{http::StatusCode, Json};
use reqwest::{redirect::Policy, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

use crate::model_get::{
    estimate_memory_gb, pull_ollama_model, verify_inference, DownloadOutcome, InstallPlan,
    TargetEngine,
};
use crate::nodes::EnrolledAgent;
use crate::probe::{backend_kind, detect_models};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pull {
    node: String,
    backend: String,
    model: String,
    embedding: bool,
    verify: bool,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    model: String,
    total_bytes: u64,
    context: u64,
    verified: bool,
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(7200))
        .build()?)
}

fn worker_endpoint(slice: &Value, pull: &Pull) -> Result<String> {
    ensure!(slice["node"].as_str() == Some(&pull.node), "wrong worker");
    ensure!(
        backend_kind(&pull.backend) == "ollama",
        "worker pulls require Ollama"
    );
    let entry = &slice["backends"][&pull.backend];
    let url = entry
        .as_str()
        .or_else(|| entry["control_url"].as_str())
        .or_else(|| entry["gateway_url"].as_str())
        .context("Ollama backend missing from worker slice, rejoin the node with Ollama running")?;
    // Enrollment rewrites loopback to the advertised address. Use the configured
    // port on this worker even when Ollama only accepts loopback connections.
    let parsed = reqwest::Url::parse(url)?;
    ensure!(
        parsed.scheme() == "http",
        "worker pulls require a local HTTP Ollama backend"
    );
    let port = parsed
        .port_or_known_default()
        .context("missing Ollama port")?;
    let (name, tag) = pull.model.split_once(':').context("expected model:tag")?;
    let valid = |part: &str| {
        part.starts_with(|ch: char| ch.is_ascii_alphanumeric())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    ensure!(
        pull.model.len() <= 256
            && name.split('/').count() <= 2
            && name.split('/').all(valid)
            && valid(tag),
        "expected an Ollama model:tag, optionally prefixed by a namespace"
    );
    Ok(format!("http://127.0.0.1:{port}"))
}

async fn pull_and_check(base: &str, pull: Pull) -> Result<Receipt> {
    let client = client()?;
    let download = pull_ollama_model(&client, base, &pull.model, None).await?;
    ensure!(
        detect_models(&client, "ollama", base)
            .await
            .iter()
            .any(|m| m.id == pull.model),
        "Ollama did not list {} after the pull",
        pull.model
    );
    if pull.verify {
        let probe =
            verify_inference(&client, base, None, &pull.model, pull.embedding, true).await?;
        ensure!(
            probe.completion_ok,
            "worker inference failed: {}",
            probe.error.unwrap_or_default()
        );
    }
    Ok(Receipt {
        model: pull.model,
        total_bytes: download.total_bytes,
        context: download.actual_context,
        verified: pull.verify,
    })
}

pub(super) async fn handle_pull(Json(pull): Json<Pull>) -> (StatusCode, Json<Value>) {
    let base = match worker_endpoint(&super::load_slice(), &pull) {
        Ok(url) => url,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":err.to_string()})),
            )
        }
    };
    match pull_and_check(&base, pull).await {
        Ok(receipt) => (StatusCode::OK, Json(json!(receipt))),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":err.to_string()})),
        ),
    }
}

/// Ask the enrolled agent to pull and check the concrete model. Only a matching
/// receipt may advance to coordinator placement.
pub async fn pull_worker_model(
    agent: &EnrolledAgent,
    plan: &InstallPlan,
    verify: bool,
) -> Result<DownloadOutcome> {
    ensure!(
        plan.engine == TargetEngine::Ollama,
        "worker pulls require Ollama"
    );
    let url = format!("{}/models/pull", agent.agent_url.trim_end_matches('/'));
    let response = client()?
        .post(url)
        .header("X-Cuttle-Token", &agent.agent_token)
        .json(&Pull {
            node: plan.target_host.clone(),
            backend: plan.backend_key.clone(),
            model: plan.model_id.clone(),
            embedding: plan.is_embedding,
            verify,
        })
        .send()
        .await
        .context("contacting worker agent, check node status")?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        bail!("worker does not support model pulls, upgrade cuttle and restart its agent");
    }
    if !status.is_success() {
        let body = response.json::<Value>().await.unwrap_or_default();
        bail!(
            "worker returned {status}: {}",
            body["error"].as_str().unwrap_or("model pull failed")
        );
    }
    let receipt = response
        .json::<Receipt>()
        .await
        .context("invalid worker pull receipt")?;
    ensure!(
        receipt.model == plan.model_id && (!verify || receipt.verified),
        "worker did not verify the requested model"
    );
    let context = receipt.context.min(plan.context);
    Ok(DownloadOutcome {
        dest_path: format!("ollama://{}", plan.model_id).into(),
        downloaded_files: Vec::new(),
        total_bytes: receipt.total_bytes,
        resumed: false,
        actual_memory_gb: estimate_memory_gb(
            receipt.total_bytes,
            context,
            plan.parameters_raw,
            plan.quant.as_deref(),
        ),
        actual_context: context,
    })
}
