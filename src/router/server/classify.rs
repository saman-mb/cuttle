//! Routing classification helpers: classifier-prompt building, tier math,
//! stub-message detection, and token estimates. Split out of `server.rs`
//! (issue #63); pure move, behavior unchanged.

use serde_json::Value;
use std::collections::HashMap;

use super::RouterConfig;

/// Ordered model candidates for a tier: the tier's own members first, then
/// heavier tiers. Under local-only, cloud members are never candidates and the
/// walk continues *down* the tier order so a cloud-only tier degrades to the
/// best local model instead of failing.
/// Build the `auto` decisioning prompt with criteria + live active tier->model inventory.
pub fn build_classifier_instruction(cfg: &RouterConfig) -> String {
    let mut lines: Vec<String> = cfg
        .criteria
        .iter()
        .map(|(tier, desc)| format!("- {tier}: {desc}"))
        .collect();
    lines.sort();
    let criteria_text = lines.join("\n");

    let mut inv_lines: Vec<String> = Vec::new();
    for tier in &cfg.tier_order {
        let Some(members) = cfg.tiers.get(tier) else {
            continue;
        };
        let active: Vec<String> = members
            .iter()
            .filter(|m| !(cfg.local_only && cfg.cloud_models.contains(*m)))
            .map(|m| {
                let is_cloud = cfg.cloud_models.contains(m);
                let is_free = cfg.free_models.contains(m);
                match (is_cloud, is_free) {
                    (true, true) => format!("{m} [cloud,free]"),
                    (true, false) => format!("{m} [cloud]"),
                    (false, true) => format!("{m} [free]"),
                    (false, false) => m.clone(),
                }
            })
            .collect();
        if !active.is_empty() {
            inv_lines.push(format!("- {tier}: {}", active.join(", ")));
        }
    }
    let mode_line = if cfg.local_only {
        "Mode: local-only (cloud disabled)"
    } else {
        "Mode: hybrid (local + cloud)"
    };
    let inventory_block = if inv_lines.is_empty() {
        String::new()
    } else {
        format!("\n{mode_line}\nActive cluster tiers:\n{}", inv_lines.join("\n"))
    };

    format!(
        "Classify the user request into exactly one tier. Pick the smallest tier that can handle it fully.\nEvaluate the FULL conversation context across all turns (not just a short confirmation like 'ok' or 'go ahead'). If the session involves coding, debugging, architecture, or multi-step reasoning, maintain that higher tier.\nCriteria:\n{criteria_text}{inventory_block}\nRespond with JSON only: {{\"tier\": \"<tier name>\", \"confidence\": <number 0..1>}}"
    )
}

pub fn tier_candidates(cfg: &RouterConfig, tier: &str, need_tokens: u64) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let idx = cfg.tier_order.iter().position(|t| t == tier).unwrap_or(0);

    fn push_members(
        cfg: &RouterConfig,
        out: &mut Vec<String>,
        tier: &str,
        need_tokens: u64,
    ) {
        if let Some(members) = cfg.tiers.get(tier) {
            // Two passes preserve declaration order while preferring local / free
            // candidates ahead of paid cloud models to conserve tokens/quota.
            let eligible: Vec<&String> = members
                .iter()
                .filter(|model| {
                    !(cfg.local_only && cfg.cloud_models.contains(*model))
                        && model_fits(&cfg.contexts, model, need_tokens)
                })
                .collect();
            for model in eligible
                .iter()
                .filter(|m| !cfg.cloud_models.contains(**m) || cfg.free_models.contains(**m))
                .chain(
                    eligible
                        .iter()
                        .filter(|m| cfg.cloud_models.contains(**m) && !cfg.free_models.contains(**m)),
                )
            {
                if !out.contains(*model) {
                    out.push((*model).clone());
                }
            }
        }
    }

    for t in cfg.tier_order.iter().skip(idx) {
        push_members(cfg, &mut out, t, need_tokens);
    }
    if cfg.local_only {
        for t in cfg.tier_order.iter().take(idx).rev() {
            push_members(cfg, &mut out, t, need_tokens);
        }
    }
    out
}

/// Coarse token estimate used only for routing/refusal decisions (~4 chars per
/// token plus per-message overhead). Good enough to keep a 100k-token prompt
/// away from a 32k model.
pub fn estimate_tokens(text: &str) -> u64 {
    ((text.chars().count() as u64).saturating_add(3)) / 4 + 16
}

/// Issue #79: token estimate for a whole conversation — the sum of
/// `message_text` over every message, joined with newlines. Shared by
/// `/route` (route_payload) and the context guard in handle_model_request
/// so the dry-run and the forwarded request always agree on `need_tokens`.
pub fn conversation_need_tokens(msgs: &[Value]) -> u64 {
    estimate_tokens(
        &msgs
            .iter()
            .map(|m| message_text(m.get("content")))
            .collect::<Vec<String>>()
            .join("\n"),
    )
}

/// A model with an unknown context window is never rejected on size.
pub fn model_fits(contexts: &HashMap<String, u64>, model: &str, need: u64) -> bool {
    contexts.get(model).map(|ctx| *ctx >= need).unwrap_or(true)
}

pub fn extract_last_user(messages: &[Value]) -> String {    for m in messages.iter().rev() {
        if m.get("role").and_then(|v| v.as_str()) == Some("user") {
            return message_text(m.get("content"));
        }
    }
    String::new()
}

/// Text of one message's content, flattened from multimodal parts. Never panics;
/// non-text parts (images, tool blobs) are skipped.
pub(crate) fn message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<&str>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Issue #40: the classifier sees the conversation, not just the last prompt:
/// system (truncated) + first user turn + last assistant turn + last user turn,
/// capped at ~2k tokens (~8k chars). Text-only; empty for empty input.
/// Issue #40: the auto path classifies on the bounded transcript when messages
/// are present, falling back to the last user message for prompt-only callers.
pub(crate) fn classify_prompt(messages: &[Value]) -> String {
    if messages.is_empty() {
        return String::new();
    }
    build_classify_context(messages)
}

/// Issue #40: floors that only ever raise a tier. Agentic floor: a
/// tools-bearing request never runs below `agentic_floor` (default "normal").
/// Context floor: payloads above `context_floor_tokens` (default 24k tokens)
/// get at least the agentic floor tier.
pub(crate) fn apply_floors(
    cfg: &RouterConfig,
    need_tokens: usize,
    has_tools: bool,
    tier: String,
) -> (String, Option<&'static str>) {
    if matches!(cfg.agentic_floor.as_deref(), Some("off" | "none")) {
        return (tier, None);
    }
    let floor_tier = cfg
        .agentic_floor
        .as_deref()
        .filter(|t| cfg.tier_order.iter().any(|x| x == t))
        .unwrap_or("normal")
        .to_string();
    let floor_rank = tier_rank(cfg, &floor_tier);
    let current_rank = tier_rank(cfg, &tier);

    if has_tools && current_rank < floor_rank {
        return (floor_tier, Some("tools floor"));
    }
    if need_tokens > cfg.context_floor_tokens as usize && current_rank < floor_rank {
        return (floor_tier, Some("context floor"));
    }
    (tier, None)
}

/// Lower index = lighter tier (tier_order is light→heavy).
pub(crate) fn tier_rank(cfg: &RouterConfig, tier: &str) -> usize {
    cfg.tier_order.iter().position(|t| t == tier).unwrap_or(usize::MAX)
}

pub(crate) fn msg_role(m: &Value) -> Option<&str> {
    m.get("role").and_then(|v| v.as_str())
}

/// Issue #40: continuation/confirmation nudges reuse the conversation's tier
/// instead of reclassifying ("continue", "ok", "okay", "go ahead", "lgtm", ...).
pub fn is_stub_message(s: &str) -> bool {
    const STUBS: &[&str] = &[
        "continue",
        "go on",
        "go ahead",
        "go",
        "proceed",
        "yes",
        "yes please",
        "yep",
        "yeah",
        "yup",
        "ok",
        "okay",
        "k",
        "ok do it",
        "ok go ahead",
        "okay go ahead",
        "sure",
        "do it",
        "do that",
        "next",
        "sounds good",
        "looks good",
        "lgtm",
        "ship it",
        "apply it",
        "make it so",
        "keep going",
        "try again",
        "carry on",
        "approved",
        "confirmed",
        "please continue",
    ];
    let norm = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['.', '!', ',', '?'])
        .trim()
        .to_lowercase();
    STUBS.contains(&norm.as_str())
}

/// Build full multi-turn session context for live classification: system head (capped
/// so system prompts cannot crowd out user turns) + first user + recent substantive
/// user turns + last assistant + last user. Distinct from `build_classify_context`
/// (issue #63): this one is the live-path transcript (mod.rs classify call) — labeled
/// sections, stub-turn filtering, up to 3 substantive intermediate user turns, and a
/// tighter 6 000-char cap; `build_classify_context` is the lightweight prompt-only
/// fallback with unlabeled sections and an 8 000-char cap.
pub fn build_session_classify_context(messages: &[Value]) -> String {
    const SYS_CAP: usize = 900;
    const TURN_CAP: usize = 1_100;
    const TOTAL_CAP: usize = 6_000;

    let mut sections: Vec<String> = Vec::new();
    let clip = |s: &str, max_chars: usize| -> String {
        let t = s.trim();
        if t.chars().count() <= max_chars {
            t.to_string()
        } else {
            let mut clipped: String = t.chars().take(max_chars).collect();
            clipped.push('…');
            clipped
        }
    };

    if let Some(sys) = messages.iter().find(|m| msg_role(m) == Some("system")) {
        let text = message_text(sys.get("content"));
        if !text.trim().is_empty() {
            sections.push(format!("[system]: {}", clip(&text, SYS_CAP)));
        }
    }

    // Collect non-system turns with indices so we keep chronological order without duplicates.
    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| msg_role(m) == Some("user"))
        .map(|(i, _)| i)
        .collect();
    let first_user_idx = user_indices.first().copied();
    let last_user_idx = user_indices.last().copied();
    let last_asst_idx = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| msg_role(m) == Some("assistant"))
        .map(|(i, _)| i);

    let mut chosen: Vec<(usize, &'static str, String)> = Vec::new();
    if let Some(idx) = first_user_idx {
        let txt = message_text(messages[idx].get("content"));
        if !txt.trim().is_empty() {
            chosen.push((idx, "first user", clip(&txt, TURN_CAP)));
        }
    }

    // Include up to 3 most recent substantive intermediate user turns so mid-session
    // complex requests aren't hidden when last user is a short follow-up like "ok".
    let mid_users: Vec<usize> = user_indices
        .iter()
        .copied()
        .filter(|&i| Some(i) != first_user_idx && Some(i) != last_user_idx)
        .filter(|&i| !is_stub_message(&message_text(messages[i].get("content"))))
        .collect();
    for idx in mid_users.into_iter().rev().take(3).rev() {
        let txt = message_text(messages[idx].get("content"));
        if !txt.trim().is_empty() {
            chosen.push((idx, "earlier user", clip(&txt, TURN_CAP)));
        }
    }

    if let Some(idx) = last_asst_idx {
        let txt = message_text(messages[idx].get("content"));
        if !txt.trim().is_empty() {
            chosen.push((idx, "last assistant", clip(&txt, TURN_CAP)));
        }
    }

    if let Some(idx) = last_user_idx {
        if Some(idx) != first_user_idx {
            let txt = message_text(messages[idx].get("content"));
            if !txt.trim().is_empty() {
                chosen.push((idx, "last user", clip(&txt, TURN_CAP)));
            }
        }
    }

    chosen.sort_by_key(|(idx, _, _)| *idx);
    for (_, label, txt) in chosen {
        sections.push(format!("[{label}]: {txt}"));
    }

    let joined = sections.join("\n");
    if joined.chars().count() <= TOTAL_CAP {
        joined
    } else {
        joined.chars().take(TOTAL_CAP).collect()
    }
}

/// Lightweight transcript for the classify-prompt path (issue #40): system head
/// (quarter-cap), first user, last assistant, last user — unlabeled, no stub or
/// intermediate-turn filtering, 8 000-char budget. The live auto path uses the
/// richer, labeled `build_session_classify_context` instead; kept separate per
/// issue #63 since merging them would change what the fallback classifier sees.
pub fn build_classify_context(messages: &[Value]) -> String {
    const MAX_CHARS: usize = 8_000;
    let mut parts: Vec<(String, String)> = Vec::new();

    if let Some(sys) = messages.iter().find(|m| msg_role(m) == Some("system")) {
        let text = message_text(sys.get("content"));
        let head: String = text.chars().take(MAX_CHARS / 4).collect();
        parts.push(("system".into(), head));
    }
    if let Some(first) = messages.iter().find(|m| msg_role(m) == Some("user")) {
        parts.push(("first user".into(), message_text(first.get("content"))));
    }
    if let Some(last_asst) = messages.iter().rev().find(|m| msg_role(m) == Some("assistant")) {
        parts.push(("last assistant".into(), message_text(last_asst.get("content"))));
    }
    if let Some(last_user) = messages.iter().rev().find(|m| msg_role(m) == Some("user")) {
        parts.push(("last user".into(), message_text(last_user.get("content"))));
    }

    let mut out = String::new();
    for (_label, text) in parts {
        if text.trim().is_empty() {
            continue;
        }
        if out.chars().count() + text.chars().count() > MAX_CHARS {
            let room = MAX_CHARS.saturating_sub(out.chars().count());
            out.push_str(&text.chars().take(room).collect::<String>());
            break;
        }
        out.push('\n');
        out.push_str(&text);
    }
    out
}
