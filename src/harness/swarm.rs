//! Offline decisions only. The client owns child lifecycles and credentials.
use anyhow::{ensure, Result};
use clap::{Args, ValueEnum};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Event {
    Progress,
    Stalled,
    Unresponsive,
    Partial,
    NoEdit,
    Blocked,
    Verified,
}

#[derive(Clone, Debug, Args)]
pub struct Recovery {
    #[arg(value_enum)]
    event: Event,
    /// Original attempt is 1. Only use partial/no-edit after confirmed termination.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    attempt: u32,
}

impl Recovery {
    pub fn decision(&self) -> Value {
        let action = match self.event {
            Event::Progress => "continue",
            Event::Stalled => "steer",
            Event::Unresponsive => "cancel-and-confirm",
            Event::Verified => "integrate",
            Event::Partial if self.attempt == 1 => "resume",
            Event::NoEdit if self.attempt == 1 => "retry",
            _ => "escalate",
        };
        json!({"action":action,"attempt":self.attempt})
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Client {
    Pi,
    Opencode,
    Copilot,
    Droid,
}

#[derive(Clone, Debug, Args)]
pub struct WorkerPlan {
    #[arg(value_enum)]
    client: Client,
    /// Exact pool returned by mode resolve
    #[arg(long)]
    pool: String,
    /// Droid's locally registered custom model ID for this pool
    #[arg(long)]
    custom_id: Option<String>,
}

impl WorkerPlan {
    pub fn render(&self) -> Result<Value> {
        let pool = &self.pool;
        ensure!(
            matches!(
                pool.as_str(),
                "pool/local-worker" | "pool/local-worker-speed" | "pool/local-worker-intelligence"
            ),
            "expected a local worker pool"
        );
        ensure!(
            self.custom_id.is_none() || matches!(self.client, Client::Droid),
            "custom IDs are specific to Droid"
        );
        let name = pool.replace("pool/local-", "cuttle-");
        let mut plan = json!({"pool":pool, "name":name, "verified":false});
        match self.client {
            Client::Pi => {
                plan["launch"] = json!({"agent":"worker","model":format!("gateway/{pool}"),"context":"fresh","async":true});
            }
            Client::Opencode => {
                plan["agent"] = json!({"mode":"subagent","description":"Execute one scoped local task","model":format!("litellm/{pool}")});
            }
            Client::Copilot => {
                plan["provider"] =
                    json!({"name":"cuttle","type":"openai","baseUrl":"<gateway-v1-url>"});
                plan["model"] = json!({"id":pool,"provider":"cuttle"});
                plan["agent"] = json!({"name":name,"description":"Execute one scoped local task","model":format!("cuttle/{pool}"),"model-policy":"required","strict-tools-list":true,"tools":["read","grep","glob","edit","execute"]});
            }
            Client::Droid => {
                plan["customModel"] = json!({"model":pool,"displayName":name,"baseUrl":"<gateway-v1-url>","provider":"generic-chat-completion-api"});
                if let Some(id) = &self.custom_id {
                    ensure!(
                        id.starts_with("custom:")
                            && id.len() > 7
                            && !id.contains(char::is_whitespace),
                        "expected registered custom: ID"
                    );
                    plan["agent"] = json!({"name":name,"description":"Execute one scoped local task","model":id});
                }
            }
        }
        Ok(plan)
    }
}
