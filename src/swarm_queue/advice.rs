//! Local, optional decision support. A missing comparison is never counted as savings.
use super::{valid, Queue};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn read(path: &Path, max: u64) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    fs::read(path).ok()
}

fn kind(q: &Queue) -> &str {
    let first = q.tasks.first().and_then(|t| t.spec.kind.as_deref());
    if q.tasks.iter().all(|t| t.spec.kind.as_deref() == first) {
        first.unwrap_or("general")
    } else {
        "mixed"
    }
}

pub(super) fn history(dir: &Path, project: &Path) -> Result<Vec<Value>> {
    ensure!(!dir.is_symlink(), "invalid queue directory");
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut files: Vec<_> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json").filter(|s| valid(s))?;
            Some((e.metadata().ok()?.modified().ok()?, id.to_owned(), e.path()))
        })
        .collect();
    files.sort_unstable_by(|a, b| b.cmp(a));
    let mut runs = Vec::new();
    for (time, id, path) in files {
        let Some(q) =
            read(&path, 8 * 1024 * 1024).and_then(|v| serde_json::from_slice::<Queue>(&v).ok())
        else {
            continue;
        };
        if q.project != project || q.tasks.is_empty() {
            continue;
        }
        let mut usage = json!({});
        if let Some(u) = read(&dir.join(format!("{id}.usage.json")), 4096)
            .and_then(|v| serde_json::from_slice::<Value>(&v).ok())
            .filter(|u| u["run"] == id)
        {
            for k in [
                "turns",
                "tokens",
                "priced_turns",
                "estimated_cost",
                "wakes",
                "stops",
                "echo_turns",
                "tool_calls",
                "queue_actions",
                "queue_checks",
            ] {
                if u[k].as_f64().is_some_and(|v| v >= 0.) {
                    usage[k] = u[k].clone();
                }
            }
            if let Some(brain) = u["brain"].as_str().filter(|s| s.len() <= 256) {
                usage["brain"] = json!(brain);
            }
        }
        let mut routes = std::collections::BTreeMap::new();
        for task in &q.tasks {
            if let Some(model) = task.model.as_deref() {
                let row = routes
                    .entry((model, task.spec.kind.as_deref()))
                    .or_insert([0usize; 2]);
                row[0] += 1;
                row[1] +=
                    usize::from(task.state == "verified" && !task.rescued && task.attempts == 1);
            }
        }
        let routes:Vec<_>=routes.into_iter().map(|((model,kind),[tasks,first_pass])|
            json!({"model":model,"kind":kind,"tasks":tasks,"first_pass":first_pass})).collect();
        runs.push(json!({
            "run":id,"updated_ms":time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),
            "pool":q.pool,"kind":kind(&q),"total":q.tasks.len(),"metrics":q.metrics(),
            "integrated":q.integration.is_some(),"paused":q.paused,"usage":usage,"routes":routes
        }));
        if runs.len() == 50 {
            break;
        }
    }
    Ok(runs)
}

pub(super) fn advise(q: &Queue, input: &Value, history: &[Value]) -> Result<Value> {
    let amount = |k: &str| -> Result<Option<f64>> {
        let Some(n) = input.get(k) else {
            return Ok(None);
        };
        Ok(Some(
            n.as_f64()
                .filter(|v| *v >= 0.)
                .ok_or_else(|| anyhow::anyhow!("invalid {k}"))?,
        ))
    };
    let solo = amount("solo_cost")?.filter(|c| *c > 0.);
    let estimate = amount("delegated_cost")?;
    let width = q.ready().len();
    let comparable: Vec<_> = history
        .iter()
        .filter(|r| {
            r["pool"] == q.pool
                && r["kind"] == kind(q)
                && r["total"] == q.tasks.len()
                && input["brain"].as_str().is_some()
                && r["usage"]["brain"] == input["brain"]
        })
        .collect();
    let observed: Vec<_> = comparable
        .iter()
        .filter(|r| r["integrated"] == true)
        .filter_map(|r| {
            let u = &r["usage"];
            if u["turns"].as_u64()? == 0 || u["priced_turns"] != u["turns"] {
                return None;
            }
            u["estimated_cost"].as_f64().filter(|v| *v > 0.)
        })
        .collect();
    // Historical coordinator estimates may exclude planning. They can only
    // raise an explicit estimate, never create a cheaper quote.
    let historical =
        (observed.len() >= 3).then(|| observed.iter().sum::<f64>() / observed.len() as f64);
    let effective = estimate.map(|v| v.max(historical.unwrap_or_default()));
    let savings = solo
        .zip(effective)
        .map(|(a, b)| 1. - b / a)
        .filter(|v| v.is_finite());
    // Include partial/abandoned runs. Count a first pass only with final
    // acceptance, so a cheap unfinished run cannot improve the recommendation.
    let first_pass: u64 = comparable
        .iter()
        .filter(|r| r["integrated"] == true)
        .map(|r| r["metrics"]["first_pass"].as_u64().unwrap_or_default())
        .sum();
    let total = comparable.len() * q.tasks.len();
    let quality_risk = comparable.len() >= 3 && first_pass * 5 < total as u64 * 4;
    let (recommendation, reason) = if width < 2 {
        (
            "coordinator",
            "Insufficient independent work or isolated workspaces",
        )
    } else if q.tasks.iter().any(|t| {
        t.spec.check.is_none() && t.spec.objective.as_deref().unwrap_or("").trim().is_empty()
    }) {
        (
            "coordinator",
            "Define an independent check or review objective first",
        )
    } else if quality_risk {
        ("coordinator","Under 80% of comparable tasks passed first try in accepted runs. Narrow the tasks first")
    } else if savings.is_some_and(|v| v >= 0.30) {
        ("delegate", "Projected savings meet the 30% margin")
    } else if savings.is_some() {
        (
            "coordinator",
            "Insufficient projected savings after overhead",
        )
    } else {
        ("unpriced","Missing comparable estimates. Keep the task local to the coordinator or explicitly choose a small pilot")
    };
    Ok(
        json!({"recommendation":recommendation,"reason":reason,"safe_width":width,"kind":kind(q),
        "comparable_runs":comparable.len(),"estimated_savings_fraction":savings,"historical_cost_floor":historical}),
    )
}
