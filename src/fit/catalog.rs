// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::LlmModel;
use crate::fit::ModelDatabase;
use crate::fit::ModelFormat;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Minimal GGUF Header Audit (handles models absent from llmfit's HF DB)
// ---------------------------------------------------------------------------

pub(super) const GGUF_MAGIC: u32 = 0x4655_4747;
const MAX_GGUF_STRING_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GGUF_DIMS: usize = 16;

/// Architecture and weight summary extracted directly from a GGUF file header
/// without reading tensor weights.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GgufAuditSummary {
    pub model_name: Option<String>,
    pub architecture: Option<String>,
    pub gguf_version: u32,
    pub block_count: Option<u64>,
    pub attention_heads: Option<u64>,
    pub key_value_heads: Option<u64>,
    pub key_length: Option<u64>,
    pub context_length: Option<u64>,
    pub embedding_length: Option<u64>,
    pub expert_count: Option<u64>,
    pub expert_used_count: Option<u64>,
    pub expert_feed_forward_length: Option<u64>,
    pub kv_lora_rank: Option<u64>,
    pub vocab_size: Option<u64>,
    pub total_parameters: u64,
    pub active_parameters: Option<u64>,
    pub weights_bytes: u64,
    pub dominant_quant: Option<String>,
    pub is_moe: bool,
    pub shard_count: u32,
}

fn ggml_layout(dtype_id: u32) -> Option<(u64, u64, &'static str)> {
    match dtype_id {
        0 => Some((1, 4, "F32")),
        1 => Some((1, 2, "F16")),
        2 => Some((32, 18, "Q4_0")),
        3 => Some((32, 20, "Q4_1")),
        6 => Some((32, 22, "Q5_0")),
        7 => Some((32, 24, "Q5_1")),
        8 => Some((32, 34, "Q8_0")),
        9 => Some((32, 36, "Q8_1")),
        10 => Some((256, 84, "Q2_K")),
        11 => Some((256, 110, "Q3_K_M")),
        12 => Some((256, 144, "Q4_K_M")),
        13 => Some((256, 176, "Q5_K_M")),
        14 => Some((256, 210, "Q6_K")),
        15 => Some((256, 292, "Q8_0")),
        16..=23 | 29 => Some((256, 98, "Q3_K_M")),
        30 => Some((1, 2, "BF16")),
        34 | 35 => Some((256, 60, "I2_S")),
        39 => Some((32, 17, "MXFP4")),
        40 => Some((64, 36, "MXFP4")),
        _ => None,
    }
}

struct GgufReader<R: Read + Seek> {
    inner: R,
}

impl<R: Read + Seek> GgufReader<R> {
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), String> {
        self.inner
            .read_exact(buf)
            .map_err(|e| format!("truncated GGUF header: {e}"))
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b)?;
        Ok(b[0])
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        let mut b = [0u8; 2];
        self.read_exact(&mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, String> {
        let mut b = [0u8; 8];
        self.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn skip(&mut self, n: u64) -> Result<(), String> {
        let off: i64 = n
            .try_into()
            .map_err(|_| format!("GGUF skip offset overflow: {n}"))?;
        self.inner
            .seek(SeekFrom::Current(off))
            .map_err(|e| format!("cannot seek in GGUF header: {e}"))?;
        Ok(())
    }

    fn read_string(&mut self, wide: bool) -> Result<String, String> {
        let len = if wide {
            self.read_u64()?
        } else {
            u64::from(self.read_u32()?)
        };
        if len > MAX_GGUF_STRING_BYTES {
            return Err(format!("GGUF string exceeds safety limit: {len}"));
        }
        let mut buf = vec![0u8; len as usize];
        self.read_exact(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    fn read_scalar_or_skip(&mut self, vtype: u32, wide: bool) -> Result<Option<GgufMetaVal>, String> {
        Ok(match vtype {
            0 => Some(GgufMetaVal::U64(u64::from(self.read_u8()?))),
            1 => Some(GgufMetaVal::I64(i64::from(self.read_u8()? as i8))),
            2 => Some(GgufMetaVal::U64(u64::from(self.read_u16()?))),
            3 => Some(GgufMetaVal::I64(i64::from(self.read_u16()? as i16))),
            4 => Some(GgufMetaVal::U64(u64::from(self.read_u32()?))),
            5 => Some(GgufMetaVal::I64(i64::from(self.read_u32()? as i32))),
            6 => {
                let _ = self.read_u32()?;
                None
            }
            7 => Some(GgufMetaVal::Bool(self.read_u8()? != 0)),
            8 => Some(GgufMetaVal::Str(self.read_string(wide)?)),
            9 => {
                let elem_type = self.read_u32()?;
                let len = if wide {
                    self.read_u64()?
                } else {
                    u64::from(self.read_u32()?)
                };
                match elem_type {
                    0 | 1 | 7 => self.skip(len)?,
                    2 | 3 => self.skip(len.saturating_mul(2))?,
                    4..=6 => self.skip(len.saturating_mul(4))?,
                    10..=12 => self.skip(len.saturating_mul(8))?,
                    8 => {
                        for _ in 0..len {
                            let slen = if wide {
                                self.read_u64()?
                            } else {
                                u64::from(self.read_u32()?)
                            };
                            self.skip(slen)?;
                        }
                    }
                    other => return Err(format!("unsupported GGUF array element type {other}")),
                }
                None
            }
            10 => Some(GgufMetaVal::U64(self.read_u64()?)),
            11 => Some(GgufMetaVal::I64(self.read_u64()? as i64)),
            12 => {
                let _ = self.read_u64()?;
                None
            }
            other => return Err(format!("unknown GGUF metadata value type {other}")),
        })
    }
}

#[derive(Debug, Clone)]
enum GgufMetaVal {
    U64(u64),
    I64(i64),
    Bool(bool),
    Str(String),
}

impl GgufMetaVal {
    fn as_u64(&self) -> Option<u64> {
        match self {
            GgufMetaVal::U64(v) => Some(*v),
            GgufMetaVal::I64(v) if *v >= 0 => Some(*v as u64),
            GgufMetaVal::Bool(b) => Some(u64::from(*b)),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            GgufMetaVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

/// Detect sharded GGUF filename suffix `...-NNNNN-of-MMMMM.gguf` -> `MMMMM`.
fn parse_gguf_shard_total(name: &str) -> u32 {
    let Some(stem) = name.strip_suffix(".gguf") else {
        return 1;
    };
    let Some((prefix, total_str)) = stem.rsplit_once("-of-") else {
        return 1;
    };
    let Some((_, idx_str)) = prefix.rsplit_once('-') else {
        return 1;
    };
    if idx_str.len() == 5
        && total_str.len() == 5
        && idx_str.chars().all(|c| c.is_ascii_digit())
        && total_str.chars().all(|c| c.is_ascii_digit())
    {
        total_str.parse::<u32>().ok().filter(|&n| n >= 1).unwrap_or(1)
    } else {
        1
    }
}

/// Inspect a GGUF header from any seekable reader.
pub fn inspect_gguf_header<R: Read + Seek>(
    reader: R,
    shard_count: u32,
) -> Result<GgufAuditSummary, String> {
    let mut r = GgufReader { inner: reader };
    let magic = r.read_u32()?;
    if magic != GGUF_MAGIC {
        return Err(format!("not a GGUF file (bad magic {magic:#010x})"));
    }
    let version = r.read_u32()?;
    if !(1..=3).contains(&version) {
        return Err(format!("unsupported GGUF version {version}"));
    }
    let wide = version >= 2;
    let (tensor_count, kv_count) = if wide {
        (r.read_u64()?, r.read_u64()?)
    } else {
        (u64::from(r.read_u32()?), u64::from(r.read_u32()?))
    };

    let mut meta: BTreeMap<String, GgufMetaVal> = BTreeMap::new();
    for _ in 0..kv_count {
        let key = r.read_string(wide)?;
        let vtype = r.read_u32()?;
        if let Some(val) = r.read_scalar_or_skip(vtype, wide)? {
            meta.insert(key, val);
        }
    }

    let mut total_parameters = 0u64;
    let mut routed_expert_elements = 0u64;
    let mut has_routed_experts = false;
    let mut weights_bytes = 0u64;
    let mut quant_bytes: HashMap<&'static str, u64> = HashMap::new();

    for _ in 0..tensor_count {
        let name = r.read_string(wide)?;
        let ndims = r.read_u32()? as usize;
        if ndims == 0 || ndims > MAX_GGUF_DIMS {
            return Err(format!("tensor '{name}' has implausible ndims {ndims}"));
        }
        let mut elements = 1u64;
        for _ in 0..ndims {
            elements = elements.saturating_mul(r.read_u64()?);
        }
        let dtype_id = r.read_u32()?;
        let _offset = r.read_u64()?;

        total_parameters = total_parameters.saturating_add(elements);
        if name.contains("_exps.") {
            has_routed_experts = true;
            routed_expert_elements = routed_expert_elements.saturating_add(elements);
        }
        if let Some((block, tsize, label)) = ggml_layout(dtype_id) {
            let bytes = elements.div_ceil(block).saturating_mul(tsize);
            weights_bytes = weights_bytes.saturating_add(bytes);
            *quant_bytes.entry(label).or_default() += bytes;
        }
    }

    let arch = meta
        .get("general.architecture")
        .and_then(GgufMetaVal::as_str)
        .map(ToString::to_string);
    let prefix = arch.as_deref().unwrap_or("");
    let get_arch_u64 = |suffix: &str| {
        if prefix.is_empty() {
            None
        } else {
            meta.get(&format!("{prefix}.{suffix}"))
                .and_then(GgufMetaVal::as_u64)
        }
    };

    let expert_count = get_arch_u64("expert_count");
    let expert_used_count = get_arch_u64("expert_used_count");
    let scale = u64::from(shard_count.max(1));
    let total_parameters = total_parameters.saturating_mul(scale);
    let routed_expert_elements = routed_expert_elements.saturating_mul(scale);
    let weights_bytes = weights_bytes.saturating_mul(scale);

    let is_moe = has_routed_experts || expert_count.is_some_and(|c| c > 1);
    let active_parameters = if is_moe {
        match (expert_count, expert_used_count) {
            (Some(count), Some(used)) if count > 0 => {
                let inactive = routed_expert_elements
                    .saturating_mul(count.saturating_sub(used.min(count)))
                    / count;
                Some(total_parameters.saturating_sub(inactive))
            }
            _ => None,
        }
    } else {
        Some(total_parameters)
    };

    let dominant_quant = quant_bytes
        .into_iter()
        .max_by_key(|(_, b)| *b)
        .map(|(q, _)| q.to_string());

    let block_count = get_arch_u64("block_count");
    let attention_heads = get_arch_u64("attention.head_count");
    let key_value_heads = get_arch_u64("attention.head_count_kv");
    let key_length = get_arch_u64("attention.key_length");
    let context_length = get_arch_u64("context_length");
    let embedding_length = get_arch_u64("embedding_length");
    let expert_feed_forward_length = get_arch_u64("expert_feed_forward_length");
    let kv_lora_rank = get_arch_u64("attention.kv_lora_rank");
    let vocab_size = get_arch_u64("vocab_size");

    Ok(GgufAuditSummary {
        model_name: meta
            .get("general.name")
            .or_else(|| meta.get("general.basename"))
            .and_then(GgufMetaVal::as_str)
            .map(ToString::to_string),
        architecture: arch,
        gguf_version: version,
        block_count,
        attention_heads,
        key_value_heads,
        key_length,
        context_length,
        embedding_length,
        expert_count,
        expert_used_count,
        expert_feed_forward_length,
        kv_lora_rank,
        vocab_size,
        total_parameters,
        active_parameters,
        weights_bytes,
        dominant_quant,
        is_moe,
        shard_count: shard_count.max(1),
    })
}

/// Inspect a local `.gguf` file header on disk.
pub fn inspect_gguf_file(path: &Path) -> Result<GgufAuditSummary, String> {
    let f = File::open(path).map_err(|e| format!("cannot open GGUF {}: {e}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let shards = parse_gguf_shard_total(name);
    inspect_gguf_header(BufReader::new(f), shards)
}

/// Convert a `GgufAuditSummary` into an `LlmModel` compatible with `llmfit-core`.
pub fn gguf_summary_to_llm_model(summary: &GgufAuditSummary, display_name: &str) -> LlmModel {
    let params_b = (summary.total_parameters as f64) / 1e9;
    let quant = summary
        .dominant_quant
        .clone()
        .unwrap_or_else(|| "Q4_K_M".to_string());
    let param_str = if params_b >= 1.0 {
        format!("{params_b:.1}B")
    } else {
        format!("{:.0}M", params_b * 1000.0)
    };
    let head_dim = summary.key_length.or_else(|| {
        match (summary.embedding_length, summary.attention_heads) {
            (Some(emb), Some(h)) if h > 0 => Some(emb / h),
            _ => None,
        }
    });
    let weights_gb = (summary.weights_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
    let min_ram = (weights_gb + 0.5).max(0.5);

    LlmModel {
        name: summary
            .model_name
            .clone()
            .unwrap_or_else(|| display_name.to_string()),
        provider: "gguf".to_string(),
        parameter_count: param_str,
        parameters_raw: (summary.total_parameters > 0).then_some(summary.total_parameters),
        min_ram_gb: min_ram,
        recommended_ram_gb: min_ram * 1.25,
        min_vram_gb: Some(min_ram),
        quantization: quant,
        context_length: summary
            .context_length
            .and_then(|c| u32::try_from(c).ok())
            .unwrap_or(32_768),
        use_case: "General text generation".to_string(),
        is_moe: summary.is_moe,
        num_experts: summary.expert_count.and_then(|v| u32::try_from(v).ok()),
        active_experts: summary
            .expert_used_count
            .and_then(|v| u32::try_from(v).ok()),
        active_parameters: summary.active_parameters,
        release_date: None,
        gguf_sources: Vec::new(),
        capabilities: Vec::new(),
        languages: Vec::new(),
        format: ModelFormat::Gguf,
        num_attention_heads: summary.attention_heads.and_then(|v| u32::try_from(v).ok()),
        num_key_value_heads: summary.key_value_heads.and_then(|v| u32::try_from(v).ok()),
        num_hidden_layers: summary.block_count.and_then(|v| u32::try_from(v).ok()),
        head_dim: head_dim.and_then(|v| u32::try_from(v).ok()),
        attention_layout: None,
        license: None,
        hidden_size: summary
            .embedding_length
            .and_then(|v| u32::try_from(v).ok()),
        moe_intermediate_size: summary
            .expert_feed_forward_length
            .and_then(|v| u32::try_from(v).ok()),
        vocab_size: summary.vocab_size.and_then(|v| u32::try_from(v).ok()),
        shared_expert_intermediate_size: None,
        architecture: summary.architecture.clone(),
    }
}

// ---------------------------------------------------------------------------
// Catalog Loading & Model Resolution
// ---------------------------------------------------------------------------

/// Lazily load and cache the merged `llmfit-core` catalog (embedded + local
/// `hf_models_cache.json` + custom models).
pub fn cached_model_catalog() -> &'static [LlmModel] {
    static CATALOG: OnceLock<Vec<LlmModel>> = OnceLock::new();
    CATALOG.get_or_init(|| ModelDatabase::new().get_all_models().clone())
}

pub(super) fn strip_model_suffixes(raw: &str) -> String {
    let base = raw.rsplit('/').next().unwrap_or(raw).to_lowercase();
    let base = base.split(':').next().unwrap_or(&base);
    let mut s = base.trim_end_matches(".gguf").to_string();
    for suffix in [
        "-gguf",
        "-mlx-4bit",
        "-mlx-8bit",
        "-mlx-6bit",
        "-mlx-bf16",
        "-mlx",
        "-oq4e-mtp",
        "-oq4e",
        "-mtp",
        "-4bit",
        "-8bit",
        "-q4_k_m",
        "-q8_0",
        "-optimized-quality",
        "-instruct",
        "-chat",
    ] {
        if let Some(trimmed) = s.strip_suffix(suffix) {
            s = trimmed.to_string();
        }
    }
    if let Some(rest) = s.strip_prefix("mtplx-") {
        s = rest.to_string();
    }
    s
}

pub(super) fn alnum_norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Resolve a model identifier against a slice of `LlmModel`s, rejecting
/// speculative-decoding draft heads (Eagle3/DFlash) and low-confidence matches.
pub fn resolve_model_in_catalog<'a>(catalog: &'a [LlmModel], query: &str) -> Option<&'a LlmModel> {
    let q_trim = query.trim();
    if q_trim.is_empty() {
        return None;
    }
    let q_lower = q_trim.to_lowercase();
    let q_stripped = strip_model_suffixes(q_trim);
    let q_norm = alnum_norm(&q_stripped);

    let candidates: Vec<&LlmModel> = catalog
        .iter()
        .filter(|m| !m.is_sanitization_demoted() && !m.requires_specialized_runtime())
        .collect();

    // 1. Exact full-repo or repo-basename match (preferring canonical providers).
    if let Some(found) = candidates.iter().copied().find(|m| {
        m.name.eq_ignore_ascii_case(q_trim)
            || m.name
                .rsplit('/')
                .next()
                .is_some_and(|b| b.eq_ignore_ascii_case(q_trim))
    }) {
        return Some(found);
    }

    // 2. Normalized stripped match (handles `llama3.2:latest`, `GLM-4.7-Flash-4bit`, etc.).
    let mut norm_matches: Vec<&LlmModel> = candidates
        .iter()
        .copied()
        .filter(|m| {
            let m_norm = alnum_norm(&strip_model_suffixes(&m.name));
            let m_raw_norm = alnum_norm(m.name.rsplit('/').next().unwrap_or(&m.name));
            m_norm == q_norm || m_raw_norm == q_norm
        })
        .collect();

    if !norm_matches.is_empty() {
        norm_matches.sort_by_key(|m| model_match_rank(m, &q_lower));
        return norm_matches.into_iter().next();
    }

    // 3. Prefix/token match where all stripped query tokens appear in the model
    //    name (guarding against version drift like `qwen4` matching `qwen3`).
    let q_tokens: Vec<&str> = q_stripped
        .split(['-', '_', '.', ' ', '/'])
        .filter(|t| !t.is_empty())
        .collect();
    if q_tokens.is_empty() {
        return None;
    }
    let mut token_matches: Vec<&LlmModel> = candidates
        .into_iter()
        .filter(|m| {
            let m_lower = m.name.to_lowercase();
            let m_tokens: Vec<&str> = m_lower
                .rsplit('/')
                .next()
                .unwrap_or(&m_lower)
                .split(['-', '_', ' ', '/'])
                .filter(|t| !t.is_empty())
                .collect();
            q_tokens.iter().all(|qt| {
                m_tokens.iter().any(|mt| {
                    *mt == *qt || (qt.len() >= 3 && mt.starts_with(qt))
                })
            })
        })
        .collect();

    token_matches.sort_by_key(|m| model_match_rank(m, &q_lower));
    token_matches.into_iter().next()
}

pub(super) fn model_match_rank(m: &LlmModel, q_lower: &str) -> (u8, u8, usize) {
    let lower = m.name.to_lowercase();
    let official_tier = if lower.starts_with("qwen/")
        || lower.starts_with("meta-llama/")
        || lower.starts_with("google/")
        || lower.starts_with("deepseek-ai/")
        || lower.starts_with("zai-org/")
        || lower.starts_with("openai/")
        || lower.starts_with("mistralai/")
        || lower.starts_with("moonshotai/")
    {
        0
    } else if lower.contains("abliterated") || lower.contains("uncensored") {
        2
    } else {
        1
    };
    let fmt_tier = if (q_lower.contains("mlx") || q_lower.contains("4bit")) && m.is_mlx_model() {
        0
    } else if m.format == ModelFormat::Gguf {
        1
    } else {
        2
    };
    (official_tier, fmt_tier, m.name.len())
}
