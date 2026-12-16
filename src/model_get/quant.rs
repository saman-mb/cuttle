use anyhow::{bail, Result};
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::OnceLock;

use super::types::*;

// ---------------------------------------------------------------------------
// Quantization, naming, and memory/context helpers
// ---------------------------------------------------------------------------

fn quant_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[-_./])((?:UD-)?(?:IQ[1-4]_(?:XXS|XS|S|M|NL)|Q[2-8]_(?:K_(?:XL|L|M|S)|K|0_4_[48]|0_8_8|[01])|MXFP4_MOE|MXFP4|TQ[12]_0|BF16|FP16|F16|F32))(?:[-_.]|$)",
        )
        .expect("valid quant regex")
    })
}

fn shard_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[-_.](\d{5})-of-(\d{5})\.gguf$").expect("valid shard regex"))
}

fn param_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[-_/:])(\d+(?:\.\d+)?)\s*([bm])(?:[-_/:A-Z]|$)").expect("param regex")
    })
}

fn moe_active_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[-_/])a(\d+(?:\.\d+)?)[bm](?:[-_/]|$)").expect("moe regex")
    })
}

/// Returns true if `path` refers to a multimodal projector GGUF (`mmproj*.gguf`).
pub fn is_mmproj_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    name.starts_with("mmproj") || name.contains("-mmproj-") || name.contains("_mmproj_")
}

/// Extract a normalized GGUF quantization label (e.g. `Q4_K_M`, `IQ4_XS`, `Q8_0`)
/// from a GGUF file path (supporting split shards and quant subdirectories).
pub fn extract_gguf_quant(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    if !lower.ends_with(".gguf") {
        return None;
    }
    let clean = shard_regex().replace(path, ".gguf");
    let filename = clean.rsplit('/').next().unwrap_or(&clean);
    let stem = filename
        .strip_suffix(".gguf")
        .or_else(|| filename.strip_suffix(".GGUF"))
        .unwrap_or(filename);

    if let Some(caps) = quant_regex().captures(stem) {
        return caps.get(1).map(|m| m.as_str().to_ascii_uppercase());
    }

    // Fallback: inspect parent directory segments (e.g. `Q4_K_M/model-00001-of-00002.gguf`).
    let mut parts: Vec<&str> = clean.split('/').collect();
    if parts.len() > 1 {
        parts.pop();
        for seg in parts.into_iter().rev() {
            if let Some(caps) = quant_regex().captures(seg) {
                return caps.get(1).map(|m| m.as_str().to_ascii_uppercase());
            }
        }
    }
    None
}

fn shard_info(path: &str) -> (String, u32) {
    if let Some(caps) = shard_regex().captures(path) {
        let idx = caps
            .get(1)
            .and_then(|m| m.as_str().parse::<u32>().ok())
            .unwrap_or(0);
        let base = shard_regex().replace(path, ".gguf").into_owned();
        (base, idx)
    } else {
        (path.to_string(), 0)
    }
}

fn quant_rank(quant: &str) -> usize {
    let upper = quant.to_ascii_uppercase();
    PREFERRED_QUANT_ORDER
        .iter()
        .position(|q| *q == upper)
        .unwrap_or(PREFERRED_QUANT_ORDER.len())
}

/// Group repository `.gguf` files into sorted quantization variants, merging
/// multi-part shards and excluding `mmproj` files.
pub fn parse_gguf_variants(files: &[RepoFile]) -> Vec<GgufQuantVariant> {
    let mut grouped: BTreeMap<(String, String), Vec<(u32, RepoFile)>> = BTreeMap::new();

    for f in files {
        if !f.path.to_ascii_lowercase().ends_with(".gguf") || is_mmproj_file(&f.path) {
            continue;
        }
        let quant = extract_gguf_quant(&f.path).unwrap_or_else(|| "GGUF".to_string());
        let (base_key, idx) = shard_info(&f.path);
        grouped
            .entry((quant, base_key))
            .or_default()
            .push((idx, f.clone()));
    }

    let mut variants: Vec<GgufQuantVariant> = grouped
        .into_iter()
        .map(|((quant, _), mut items)| {
            items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
            let is_split = items.len() > 1;
            let files: Vec<RepoFile> = items.into_iter().map(|(_, f)| f).collect();
            let total_bytes = files.iter().map(|f| f.size_bytes).sum();
            GgufQuantVariant {
                quant,
                files,
                total_bytes,
                is_split,
            }
        })
        .collect();

    variants.sort_by(|a, b| {
        quant_rank(&a.quant)
            .cmp(&quant_rank(&b.quant))
            .then_with(|| a.is_split.cmp(&b.is_split))
            .then_with(|| a.total_bytes.cmp(&b.total_bytes))
            .then_with(|| a.quant.cmp(&b.quant))
    });
    variants
}

/// Select the requested quantization variant (case-insensitive) or the best default
/// quantization (`Q4_K_M` preferred).
pub fn select_gguf_variant<'a>(
    variants: &'a [GgufQuantVariant],
    preferred_quant: Option<&str>,
) -> Result<&'a GgufQuantVariant> {
    if variants.is_empty() {
        bail!("no GGUF weight files found in repository");
    }
    let Some(req) = preferred_quant.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(&variants[0]);
    };
    let req_upper = req.to_ascii_uppercase();
    if let Some(exact) = variants
        .iter()
        .find(|v| v.quant.eq_ignore_ascii_case(&req_upper))
    {
        return Ok(exact);
    }
    if let Some(partial) = variants
        .iter()
        .find(|v| v.quant.to_ascii_uppercase().contains(&req_upper))
    {
        return Ok(partial);
    }
    let avail: Vec<&str> = variants.iter().map(|v| v.quant.as_str()).collect();
    bail!(
        "quantization '{req}' not available (found: {})",
        avail.join(", ")
    );
}

/// Normalize an Ollama model reference into a canonical `name:tag` form, or `None`
/// if the input looks like a Hugging Face repo path (`owner/repo`).
pub fn normalize_ollama_tag(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("ollama://")
        .or_else(|| trimmed.strip_prefix("ollama:"))
        .or_else(|| trimmed.strip_prefix("https://registry.ollama.ai/library/"))
        .or_else(|| trimmed.strip_prefix("registry.ollama.ai/library/"))
        .or_else(|| trimmed.strip_prefix("library/"));

    if let Some(s) = stripped {
        let s = s.trim_matches('/');
        if s.is_empty() {
            return None;
        }
        return Some(if s.contains(':') {
            s.to_string()
        } else {
            format!("{s}:latest")
        });
    }

    if trimmed.contains('/') {
        return None;
    }
    if trimmed.contains(':') {
        return Some(trimmed.to_string());
    }
    None
}

pub(crate) fn parse_param_info(text: &str) -> (Option<String>, Option<u64>, bool) {
    let is_moe = moe_active_regex().is_match(text) || text.to_ascii_lowercase().contains("moe");
    if let Some(caps) = param_regex().captures(text) {
        let num_str = caps.get(1).map(|m| m.as_str()).unwrap_or("0");
        let unit = caps
            .get(2)
            .map(|m| m.as_str().to_ascii_uppercase())
            .unwrap_or_else(|| "B".to_string());
        if let Ok(num) = num_str.parse::<f64>() {
            let mult = if unit == "M" { 1e6 } else { 1e9 };
            let raw = (num * mult) as u64;
            let label = if (num.fract()).abs() < 1e-6 {
                format!("{}{unit}", num as u64)
            } else {
                format!("{num}{unit}")
            };
            return (Some(label), Some(raw), is_moe);
        }
    }
    (None, None, is_moe)
}

pub(crate) fn parse_active_param_raw(text: &str) -> Option<u64> {
    let caps = moe_active_regex().captures(text)?;
    let num: f64 = caps.get(1)?.as_str().parse().ok()?;
    let matched = caps.get(0)?.as_str().to_ascii_lowercase();
    let mult = if matched.contains('m') && !matched.contains('b') {
        1e6
    } else {
        1e9
    };
    Some((num * mult) as u64)
}

pub(crate) fn quant_bytes_per_param(quant: Option<&str>) -> f64 {
    let q = quant.unwrap_or("Q4_K_M").to_ascii_uppercase();
    if q.contains("BF16") || q.contains("F16") || q.contains("FP16") || q.contains("16BIT") {
        2.0
    } else if q.contains("F32") {
        4.0
    } else if q.contains("Q8") || q.contains("8BIT") {
        1.05
    } else if q.contains("Q6") || q.contains("6BIT") {
        0.82
    } else if q.contains("Q5") || q.contains("5BIT") {
        0.72
    } else if q.contains("Q3") || q.contains("3BIT") {
        0.48
    } else if q.contains("Q2") || q.contains("2BIT") {
        0.35
    } else {
        0.58
    }
}

/// Estimate resident memory footprint in GiB from weight size, context length,
/// parameter count, and quantization.
pub fn estimate_memory_gb(
    weight_bytes: u64,
    context: u64,
    parameters_raw: Option<u64>,
    quant: Option<&str>,
) -> f64 {
    let gib = 1024_f64.powi(3);
    let bpp = quant_bytes_per_param(quant);
    let weights_gb = if weight_bytes > 0 {
        weight_bytes as f64 / gib
    } else if let Some(p) = parameters_raw {
        (p as f64 * bpp) / gib
    } else {
        4.0
    };

    let params_b = parameters_raw
        .map(|p| (p as f64) / 1e9)
        .unwrap_or_else(|| (weights_gb * gib / bpp) / 1e9)
        .max(0.5);

    // Approximate GQA fp16 KV cache footprint + runtime compute buffers.
    let kv_bytes_per_tok = params_b.powf(0.6) * 24_000.0;
    let kv_gb = ((context as f64) * kv_bytes_per_tok) / gib;
    let runtime_overhead_gb = (weights_gb * 0.08).clamp(0.15, 1.5);
    let total = (weights_gb + kv_gb + runtime_overhead_gb).max(0.1);
    (total * 100.0).round() / 100.0
}

/// Show every known depth when one logical alias spans multiple placements.
pub fn fleet_label(name: &str, placements: &serde_json::Value) -> String {
    let labels: std::collections::BTreeSet<_> = placements
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let hint = |key: &str| p[key].as_str().unwrap_or("");
            if let Some(label) = p["display_name"].as_str() {
                label.to_owned()
            } else {
                precision_label(name, &[hint("quant"), hint("model_file"), hint("model_id")])
            }
        })
        .collect();
    if labels.is_empty() {
        name.to_owned()
    } else {
        labels.into_iter().collect::<Vec<_>>().join(" / ")
    }
}

/// Nominal precision from an explicit quant, an engine ID or a weight filename.
/// Do not infer precision from parameter counts, model generations or file size.
pub fn precision_label(name: &str, hints: &[&str]) -> String {
    static PRECISION: OnceLock<Regex> = OnceLock::new();
    let re = PRECISION.get_or_init(|| Regex::new(
        r"(?i)(?:^|[-_./: ])(?:(?:o|i|t)?q([1-8](?:\.[0-9]+)?)[eh]?|(?:bf|fp|f|mxfp)(4|8|16|32)|([1-8](?:\.[0-9]+)?|16|32)[- ]?bits?)(?:$|[-_./: ])"
    ).expect("precision pattern"));
    let lower = name.to_ascii_lowercase();
    if (lower.ends_with("bit") || lower.ends_with("bits")) && re.is_match(name) {
        return name.to_owned();
    }
    for hint in hints.iter().copied().chain(std::iter::once(name)) {
        if let Some(c) = re.captures(hint) {
            let bits = c.iter().skip(1).flatten().next().unwrap().as_str();
            return format!("{name}-{bits}bit");
        }
    }
    name.to_owned()
}

/// Derive a clean `cluster.yaml` model key from an HF repo id or Ollama tag.
pub fn derive_logical_model_name(display_id: &str, quant: Option<&str>) -> String {
    let tail = display_id.rsplit('/').next().unwrap_or(display_id);
    let base = tail
        .trim()
        .trim_end_matches("-GGUF")
        .trim_end_matches("-gguf")
        .replace(':', "-");
    let mut slug = String::with_capacity(base.len());
    let mut prev_dash = false;
    for ch in base.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
            slug.push(c);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    let slug = if slug.is_empty() {
        "model".to_string()
    } else {
        slug
    };
    if let Some(q) = quant {
        let q_lower = q.to_ascii_lowercase().replace('_', "-");
        if !slug.contains(&q_lower) && !slug.ends_with("-latest") {
            return precision_label(&format!("{slug}-{q_lower}"), &[q]);
        }
    }
    precision_label(&slug, &[quant.unwrap_or(""), tail])
}

/// Format a byte count into a concise human-readable size string.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod naming {
    use super::*;
    #[test]
    fn depth_is_explicit_idempotent_and_not_a_parameter_count() {
        for (hint, expected) in [
            ("x-oQ4e-mtp", "x-4bit"),
            ("x-oQ2.5h-ngram", "x-2.5bit"),
            ("x-UD-Q8_K_XL.gguf", "x-8bit"),
            ("IQ3_XS", "x-3bit"),
            ("mlx-4bit", "x-4bit"),
            ("x-BF16", "x-16bit"),
            ("x-15B-A2.5B", "x"),
            ("Qwen4-35B", "x"),
            ("model-00004-of-00016.gguf", "x"),
        ] {
            assert_eq!(precision_label("x", &[hint]), expected);
            assert_eq!(precision_label(expected, &[hint]), expected);
        }
        assert_eq!(
            fleet_label(
                "x",
                &serde_json::json!([{"model_id":"x-oQ4e"},{"model_file":"x-Q8_0.gguf"}])
            ),
            "x-4bit / x-8bit"
        );
        assert_eq!(
            derive_logical_model_name("org/Tiny-GGUF", Some("Q4_K_M")),
            "tiny-q4-k-m-4bit"
        );
    }
}
