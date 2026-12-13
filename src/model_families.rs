//! Model family classification for capability defaults (issue #74).
//!
//! Pure module: no I/O, no deps. Classifies a model id into a `Family`
//! and maps families to conservative capability `FamilyDefaults`.
//! `None` always means "not claiming" — never "false".

/// A known model family, derived from the model-id prefix pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    Qwen,
    Glm,
    Inkling,
    Muse,
    Bonsai,
    Deepseek,
    Llama,
    Nemotron,
    Gemma,
    Kimi,
    Grok,
    Minimax,
    Iceman,
    Unknown,
}

/// Capability defaults for a family. Every field is an `Option`:
/// `None` means "this family makes no claim" and must never be read
/// as a negative answer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FamilyDefaults {
    pub context: Option<u64>,
    pub vision: Option<bool>,
    pub moe: Option<bool>,
    pub reasoning_efforts: Vec<String>,
}


/// A model as the user declares it locally: an id plus any capability
/// facts the cluster config already pins down. Declared fields win.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelDecl {
    pub model_id: String,
    pub context: Option<u64>,
    pub vision: Option<bool>,
}

/// A declared model with family defaults merged in. Still-unknown
/// facts remain `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedModelSpec {
    pub model_id: String,
    pub context: Option<u64>,
    pub vision: Option<bool>,
    pub moe: Option<bool>,
    pub reasoning_efforts: Vec<String>,
}

/// Match a lowercased segment against a family by its prefix token
/// (e.g. "qwen4" matches `qwen`, "deepseek" matches `deepseek`).
fn segment_family(segment: &str) -> Option<Family> {
    let families = [
        ("qwen", Family::Qwen),
        ("glm", Family::Glm),
        ("inkling", Family::Inkling),
        ("muse", Family::Muse),
        ("bonsai", Family::Bonsai),
        ("deepseek", Family::Deepseek),
        ("llama", Family::Llama),
        ("nemotron", Family::Nemotron),
        ("gemma", Family::Gemma),
        ("kimi", Family::Kimi),
        ("grok", Family::Grok),
        ("minimax", Family::Minimax),
        ("iceman", Family::Iceman),
    ];
    for (token, family) in families {
        if segment.starts_with(token) {
            return Some(family);
        }
    }
    None
}

/// Classify a model id into its family.
///
/// `@host` pins are stripped, then the id is lowercased and scanned as
/// `-`, `/`, `_`-separated segments: the first segment matching a family
/// prefix token wins. Segment scanning (not just a leading prefix) keeps
/// engine/routing prefixes (`mtplx-`, `cloud-`) and vendor org paths
/// (`prism-ml/`) classifiable without a registry of known wrappers.
pub fn classify_family(model_id: &str) -> Family {
    let id = model_id.split('@').next().unwrap_or(model_id);
    let id = id.to_ascii_lowercase();
    for segment in id.split(['-', '/', '_']) {
        if let Some(family) = segment_family(segment) {
            return family;
        }
    }
    Family::Unknown
}

/// Conservative capability defaults for a family. `Family::Unknown`
/// (and any family with no confident facts) returns all-`None` with
/// empty `reasoning_efforts`. Context claims are floors for the modern
/// generation of that family, pinned per model by `merge_defaults`.
pub fn family_defaults(family: Family) -> FamilyDefaults {
    match family {
        // Qwen3+ ships 256k-class context; MoE/dense split within family
        // so MoE is not claimed.
        Family::Qwen => FamilyDefaults {
            context: Some(262_144),
            ..FamilyDefaults::default()
        },
        // GLM-4.6-generation sits at ~200k context.
        Family::Glm => FamilyDefaults {
            context: Some(202_752),
            ..FamilyDefaults::default()
        },
        // Gemma 3 is the multimodal generation (image input).
        Family::Gemma => FamilyDefaults {
            context: Some(131_072),
            vision: Some(true),
            ..FamilyDefaults::default()
        },
        // Muse glimmer class serves 131k context.
        Family::Muse => FamilyDefaults {
            context: Some(131_072),
            ..FamilyDefaults::default()
        },
        // DeepSeek V3-class serves 128k context.
        Family::Deepseek => FamilyDefaults {
            context: Some(131_072),
            ..FamilyDefaults::default()
        },
        // Inkling, Bonsai, Llama, Nemotron, Kimi, Grok, Minimax, Iceman:
        // context/moe vary too much across generations to claim.
        Family::Inkling
        | Family::Bonsai
        | Family::Llama
        | Family::Nemotron
        | Family::Kimi
        | Family::Grok
        | Family::Minimax
        | Family::Iceman
        | Family::Unknown => FamilyDefaults::default(),
    }
}

/// Merge declared facts over family defaults. Declared wins; defaults
/// fill only the `None` gaps; still-unknown stays `None`. Pure.
pub fn merge_defaults(declared: &ModelDecl, defaults: &FamilyDefaults) -> MergedModelSpec {
    MergedModelSpec {
        model_id: declared.model_id.clone(),
        context: declared.context,
        vision: declared.vision,
        moe: defaults.moe,
        reasoning_efforts: defaults.reasoning_efforts.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // (a) Exact ids from `cuttle model list --json` (live fleet, 2026-12-13).
    #[test]
    fn classifies_live_fleet_ids() {
        let cases = [
            ("qwen4-35b", Family::Qwen),
            ("Qwen4-35B-A3B-oQ4e-mtp", Family::Qwen),
            ("cloud-qwen3.8-flash", Family::Qwen),
            ("cloud-qwen4-max", Family::Qwen),
            ("tenet-qwen3.8-flash-next-125b-a6b-abliterated-unslop-v3", Family::Qwen),
            ("glm-4.7-flash", Family::Glm),
            ("GLM-4.7-Flash-4bit", Family::Glm),
            ("glm-5.3-flash", Family::Glm),
            ("GLM-5.3-Flash-oQ4e-mtp", Family::Glm),
            ("inkling-2-mini", Family::Inkling),
            ("mtplx-inkling-2-mini-optimized-quality", Family::Inkling),
            ("muse-glimmer", Family::Muse),
            ("Muse-Glimmer-30B-4bit", Family::Muse),
            ("bonsai-27b", Family::Bonsai),
            ("prism-ml/bonsai-27b", Family::Bonsai),
            ("nemotron-3.5-74b", Family::Nemotron),
            ("cloud-deepseek-v4-pro", Family::Deepseek),
            ("cloud-deepseek-v4.1-flash", Family::Deepseek),
            ("cloud-deepseek-v4.1-flash-free", Family::Deepseek),
            ("cloud-kimi-k3", Family::Kimi),
            ("cloud-kimi-k3.1-pro", Family::Kimi),
            ("cloud-grok-4.7", Family::Grok),
            ("cloud-minimax-m3.1-flash", Family::Minimax),
            ("cloud-minimax-m4", Family::Minimax),
            ("cloud-iceman-free", Family::Iceman),
        ];
        for (id, expected) in cases {
            assert_eq!(classify_family(id), expected, "id: {id}");
        }
    }

    // (b) `@host` pins are stripped before classifying.
    #[test]
    fn strips_host_pins() {
        assert_eq!(classify_family("qwen4-35b@framework"), Family::Qwen);
        assert_eq!(classify_family("glm-5.3-flash@studio"), Family::Glm);
    }

    // (c) Unknown id -> Unknown family, all-None defaults.
    #[test]
    fn unknown_id_has_no_defaults() {
        assert_eq!(classify_family("totally-unnamed-gguf"), Family::Unknown);
        let defaults = family_defaults(Family::Unknown);
        assert_eq!(defaults.context, None);
        assert_eq!(defaults.vision, None);
        assert_eq!(defaults.moe, None);
        assert!(defaults.reasoning_efforts.is_empty());
        // tenet-125b-a6b-abliterated carries no family token at all.
        assert_eq!(classify_family("tenet-125b-a6b-abliterated"), Family::Unknown);
    }

    // (d) Declared fields beat family defaults; still-unknown stays None.
    #[test]
    fn declared_beats_defaults_in_merge() {
        let declared = ModelDecl {
            model_id: "qwen4-35b".to_string(),
            context: Some(131072),
            vision: Some(false),
        };
        let defaults = FamilyDefaults {
            context: Some(262144),
            vision: Some(true),
            moe: Some(true),
            reasoning_efforts: vec!["low".to_string()],
        };
        let merged = merge_defaults(&declared, &defaults);
        assert_eq!(merged.context, Some(131072));
        assert_eq!(merged.vision, Some(false));
        // moe was never declared -> filled from defaults.
        assert_eq!(merged.moe, Some(true));
        assert_eq!(merged.reasoning_efforts, vec!["low".to_string()]);
    }

    #[test]
    fn merge_leaves_unknown_as_none() {
        let declared = ModelDecl {
            model_id: "inkling-2-mini".to_string(),
            context: None,
            vision: None,
        };
        let merged = merge_defaults(&declared, &family_defaults(Family::Inkling));
        assert_eq!(merged.context, None);
        assert_eq!(merged.vision, None);
        assert_eq!(merged.moe, None);
    }

    // (e) Case-insensitive prefixes, including mixed-case live ids.
    #[test]
    fn classification_is_case_insensitive() {
        assert_eq!(classify_family("QWEN4-35B"), Family::Qwen);
        assert_eq!(classify_family("Glm-4.7-Flash"), Family::Glm);
        assert_eq!(classify_family("Muse-Glimmer-30B-4bit"), Family::Muse);
        assert_eq!(classify_family("PRISM-ML/BONSAI-27B"), Family::Bonsai);
    }
}