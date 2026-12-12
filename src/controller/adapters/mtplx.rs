use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::time::Duration;

use super::{get_json, Adapter, BackendModel, Capabilities};

pub struct MtplxAdapter;

/// Strip the internal `model@host` deployment alias so client-facing ids stay
/// the plain declared model id.
pub fn clean_model_id(id: &str) -> &str {
    id.split('@').next().unwrap_or(id)
}

/// Identity of the model an MTPLX server currently serves, parsed from a
/// `/v1/models` response. MTPLX is single-model: `data` holds at most the
/// loaded model, so an empty/missing array means nothing is loaded.
pub fn parse_loaded_model(v1_models: &Value) -> Option<String> {
    v1_models
        .get("data")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|m| m.get("id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(clean_model_id)
        .map(str::to_string)
}

/// In-flight request count, parsed from a `/v1/mtplx/flight` response.
pub fn parse_active_requests(flight: &Value) -> u64 {
    flight
        .get("active")
        .and_then(|v| v.as_array())
        .map(|a| a.len() as u64)
        .unwrap_or(0)
}

/// The models one MTPLX backend can serve: the controller-declared set, with
/// `loaded` marking the single model the engine currently serves. Declared
/// models stay listed even when not loaded — that is the declared-vs-loaded
/// signal the controller uses to decide a swap is needed.
pub fn declared_models(declared: &[String], loaded: Option<&str>) -> Vec<BackendModel> {
    let loaded = loaded.map(clean_model_id);
    declared
        .iter()
        .map(|id| {
            let id = clean_model_id(id);
            BackendModel {
                id: id.to_string(),
                loaded: loaded == Some(id),
                ..Default::default()
            }
        })
        .collect()
}

/// What the controller should do to serve `requested` on an MTPLX backend
/// that currently serves `loaded`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MtplxSwap {
    /// Requested model is already served — route to it, no action.
    Serve { loaded: String },
    /// A swap is required but requests are in flight. The adapter never stops
    /// the engine itself; the controller must refuse and retry later.
    Busy {
        loaded: String,
        requested: String,
    },
    /// Idle backend serving a different model — the controller may restart it
    /// with `--model <to>`.
    NeedsSwap {
        from: String,
        to: String,
    },
    /// Nothing loaded yet — the controller may launch with `--model <to>`.
    Launch {
        to: String,
    },
}

/// Pure swap decision. `active_requests` comes from the engine's flight
/// endpoint; while it is nonzero a swap degrades to [`MtplxSwap::Busy`].
pub fn swap_plan(
    loaded: Option<&str>,
    requested: &str,
    active_requests: u64,
) -> MtplxSwap {
    let requested = clean_model_id(requested);
    match loaded.map(clean_model_id) {
        Some(l) if l == requested => MtplxSwap::Serve {
            loaded: l.to_string(),
        },
        Some(l) if active_requests > 0 => MtplxSwap::Busy {
            loaded: l.to_string(),
            requested: requested.to_string(),
        },
        Some(l) => MtplxSwap::NeedsSwap {
            from: l.to_string(),
            to: requested.to_string(),
        },
        None => MtplxSwap::Launch {
            to: requested.to_string(),
        },
    }
}

#[async_trait]
impl Adapter for MtplxAdapter {
    fn backend_name(&self) -> &'static str {
        "mtplx"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_ensure: false,
            supports_unload: false,
            supervise: false,
        }
    }

    async fn models(&self, client: &reqwest::Client, base: &str) -> Result<Vec<BackendModel>> {
        let url = format!("{}/v1/models", base.trim_end_matches('/'));
        let data = get_json(client, &url, Duration::from_secs(2)).await?;
        Ok(data
            .get("data")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|m| BackendModel {
                        id: m
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(clean_model_id)
                            .unwrap_or_default()
                            .to_string(),
                        loaded: true,
                        raw: m.clone(),
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Shape copied from the live MTPLX server's /v1/models response.
    const LOADED_V1_MODELS: &str = r#"{"object":"list","data":[{"id":"mtplx-inkling-2-mini-optimized-quality","object":"model","owned_by":"mtplx","capability":"chat"}]}"#;

    #[test]
    fn declared_models_lists_every_declared_model_and_only_the_loaded_one() {
        let declared = vec!["qwen3.8-flash".to_string(), "inkling-2-mini".to_string()];
        let out = declared_models(&declared, Some("inkling-2-mini"));
        assert_eq!(out.len(), 2);
        let loaded: Vec<&str> = out.iter().filter(|m| m.loaded).map(|m| m.id.as_str()).collect();
        assert_eq!(loaded, ["inkling-2-mini"]);
        assert!(out.iter().any(|m| m.id == "qwen3.8-flash" && !m.loaded));
    }

    #[test]
    fn declared_models_strips_host_aliases_so_ids_stay_clean() {
        let declared = vec!["qwen@studio".to_string()];
        let out = declared_models(&declared, Some("qwen"));
        assert_eq!(out[0].id, "qwen");
        assert!(out[0].loaded);
    }

    #[test]
    fn parse_loaded_model_identifies_the_serving_model() {
        let v: serde_json::Value = serde_json::from_str(LOADED_V1_MODELS).unwrap();
        assert_eq!(
            parse_loaded_model(&v).as_deref(),
            Some("mtplx-inkling-2-mini-optimized-quality")
        );
        assert_eq!(parse_loaded_model(&json!({"data": []})), None);
        assert_eq!(parse_loaded_model(&json!({})), None);
        assert_eq!(parse_loaded_model(&json!({"data": [{"id": ""}]})), None);
    }

    #[test]
    fn parse_active_requests_counts_in_flight_entries() {
        let v = json!({"active": [{"id": "a"}, {"id": "b"}], "recent": []});
        assert_eq!(parse_active_requests(&v), 2);
        assert_eq!(parse_active_requests(&json!({"active": []})), 0);
        assert_eq!(parse_active_requests(&json!({})), 0);
    }

    #[test]
    fn swap_plan_reports_needs_swap_and_launch_without_stopping() {
        assert_eq!(
            swap_plan(Some("inkling-2-mini"), "qwen3.8-flash", 0),
            MtplxSwap::NeedsSwap {
                from: "inkling-2-mini".to_string(),
                to: "qwen3.8-flash".to_string(),
            }
        );
        assert_eq!(
            swap_plan(Some("inkling-2-mini"), "inkling-2-mini", 3),
            MtplxSwap::Serve {
                loaded: "inkling-2-mini".to_string()
            }
        );
        assert_eq!(
            swap_plan(None, "qwen3.8-flash", 0),
            MtplxSwap::Launch {
                to: "qwen3.8-flash".to_string()
            }
        );
    }

    #[test]
    fn swap_plan_yields_busy_refusal_instead_of_a_stop_when_requests_are_in_flight() {
        match swap_plan(Some("inkling-2-mini"), "qwen3.8-flash", 2) {
            MtplxSwap::Busy { loaded, requested } => {
                assert_eq!(loaded, "inkling-2-mini");
                assert_eq!(requested, "qwen3.8-flash");
            }
            other => panic!("expected Busy refusal signal, got {other:?}"),
        }
    }

    #[test]
    fn clean_model_id_drops_the_internal_host_alias() {
        assert_eq!(clean_model_id("qwen@studio"), "qwen");
        assert_eq!(clean_model_id("qwen"), "qwen");
    }
}
