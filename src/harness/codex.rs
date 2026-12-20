//! Configure Codex for a cuttle gateway: detect Codex, merge only the
//! `[model_providers.cuttle]` section into `~/.codex/config.toml`, preserve all
//! existing settings/comments/providers, back up before mutating, and stay
//! strictly idempotent.

use anyhow::{anyhow, Result};
use std::fs;
use std::path::{Path, PathBuf};

use crate::harness::{
    backup_before_write, gateway_master_key, gateway_v1_url, model_capabilities,
    write_atomic_text,
};
use crate::proc;
use crate::schema::Site;

pub const PROVIDER_NAME: &str = "cuttle";

#[derive(Debug, Clone)]
pub struct CodexInstallResult {
    pub path: PathBuf,
    pub actions: Vec<String>,
    pub backups: Vec<PathBuf>,
    pub url: String,
    pub changed: bool,
}

pub fn config_dir() -> PathBuf {
    proc::home_dir().join(".codex")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn detected_with(dir: &Path, has_bin: bool) -> bool {
    dir.is_dir() || has_bin
}

/// Codex is detected when `~/.codex/` exists or `codex` is on `PATH`.
pub fn detected() -> bool {
    detected_with(&config_dir(), which::which("codex").is_ok())
}

fn toml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The Codex `auto` card: config.toml is the one harness format here that
/// can carry comments, so the gateway advertisement is comment lines inside
/// the provider table (issue #73). Only facts the site derives are stated
/// -- the widest context across served models and the vision-capable
/// models -- never an invented capability.
fn gateway_capability_comments(site: &Site) -> Vec<String> {
    let mut widest: Option<u64> = None;
    let mut vision_models = Vec::new();
    if let Some(models) = site.models_map() {
        for (k, _) in models {
            let Some(name) = k.as_str() else { continue };
            let caps = model_capabilities(site, name);
            if let Some(c) = caps.context {
                widest = Some(widest.map_or(c, |w| w.max(c)));
            }
            if caps.vision == Some(true) {
                vision_models.push(name.to_string());
            }
        }
    }
    let mut facts = Vec::new();
    if let Some(w) = widest {
        facts.push(format!("context up to {w} tokens"));
    }
    if !vision_models.is_empty() {
        facts.push(format!("vision: {}", vision_models.join(", ")));
    }
    let mut lines = vec![
        "# Cuttle Gateway serves \"auto\" plus every cluster model id; capabilities vary per model:".to_string(),
    ];
    if !facts.is_empty() {
        lines.push(format!("#   {}.", facts.join("; ")));
    }
    lines
}

/// Render the `[model_providers.cuttle]` TOML section for `site`.
pub fn render_provider_block(site: &Site) -> String {
    let url = gateway_v1_url(site);
    let key = gateway_master_key(site);
    let auth = format!("Bearer {key}");
    let router_header = crate::credentials::router_key(site)
        .map(|key| format!(", \"x-api-key\" = {}", toml_escape(key)))
        .unwrap_or_default();
    // The capability comments sit inside the table (after `name`, before
    // the endpoints) so an in-place replace rewrites them with the section
    // instead of stacking duplicates, while the header stays glued to the
    // `name` line that existing installs and tests match on.
    let mut out = format!("[model_providers.{PROVIDER_NAME}]\nname = \"Cuttle Gateway\"\n");
    for line in gateway_capability_comments(site) {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&format!(
        "base_url = {}\n\
         wire_api = \"responses\"\n\
         requires_openai_auth = false\n\
         http_headers = {{ \"Authorization\" = {}{router_header} }}",
        toml_escape(&url),
        toml_escape(&auth),
    ));
    out
}

#[derive(Debug, Clone)]
struct Section {
    segments: Vec<String>,
    start_line: usize,
    /// Inclusive line index of the last non-blank, non-comment line belonging
    /// to this section (so trailing comments above the next section stay put).
    content_end_line: usize,
}

fn is_cuttle_section(segments: &[String]) -> bool {
    segments.len() >= 2 && segments[0] == "model_providers" && segments[1] == PROVIDER_NAME
}

/// Parse a TOML table header line (`[a.b]` or `[[a.b]]`) into path segments.
fn parse_table_header(trimmed: &str, line_no: usize, path_label: &str) -> Result<Vec<String>> {
    let (is_array, rest) = if let Some(r) = trimmed.strip_prefix("[[") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix('[') {
        (false, r)
    } else {
        return Err(anyhow!("{path_label}: expected table header on line {line_no}"));
    };

    let chars: Vec<char> = rest.chars().collect();
    let mut i = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut close_idx = None;

    while i < chars.len() {
        let ch = chars[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                ']' => {
                    if is_array {
                        if i + 1 < chars.len() && chars[i + 1] == ']' {
                            close_idx = Some(i);
                            break;
                        }
                        return Err(anyhow!(
                            "{path_label} is not valid TOML (unclosed '[[' header on line {line_no})"
                        ));
                    } else {
                        close_idx = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }

    let Some(end) = close_idx else {
        return Err(anyhow!(
            "{path_label} is not valid TOML (unclosed table header on line {line_no})"
        ));
    };

    let after_idx = if is_array { end + 2 } else { end + 1 };
    let trailing: String = chars[after_idx..].iter().collect();
    let trailing = trailing.trim();
    if !trailing.is_empty() && !trailing.starts_with('#') {
        return Err(anyhow!(
            "{path_label} is not valid TOML (unexpected text after table header on line {line_no})"
        ));
    }

    let inner: String = chars[..end].iter().collect();
    parse_header_segments(&inner, line_no, path_label)
}

fn parse_header_segments(inner: &str, line_no: usize, path_label: &str) -> Result<Vec<String>> {
    let mut segments = Vec::new();
    let chars: Vec<char> = inner.chars().collect();
    let mut i = 0usize;

    loop {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let seg = if chars[i] == '"' {
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < chars.len() {
                let ch = chars[i];
                i += 1;
                if ch == '\\' && i < chars.len() {
                    s.push(chars[i]);
                    i += 1;
                } else if ch == '"' {
                    closed = true;
                    break;
                } else {
                    s.push(ch);
                }
            }
            if !closed {
                return Err(anyhow!(
                    "{path_label} is not valid TOML (unclosed quoted key on line {line_no})"
                ));
            }
            s
        } else if chars[i] == '\'' {
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < chars.len() {
                let ch = chars[i];
                i += 1;
                if ch == '\'' {
                    closed = true;
                    break;
                }
                s.push(ch);
            }
            if !closed {
                return Err(anyhow!(
                    "{path_label} is not valid TOML (unclosed literal key on line {line_no})"
                ));
            }
            s
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '.' {
                i += 1;
            }
            let s: String = chars[start..i].iter().collect();
            if s.is_empty()
                || !s
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(anyhow!(
                    "{path_label} is not valid TOML (invalid bare key '{s}' on line {line_no})"
                ));
            }
            s
        };
        segments.push(seg);

        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '.' {
            i += 1;
            continue;
        }
        return Err(anyhow!(
            "{path_label} is not valid TOML (expected '.' in table header on line {line_no})"
        ));
    }

    if segments.is_empty() {
        return Err(anyhow!(
            "{path_label} is not valid TOML (empty table header on line {line_no})"
        ));
    }
    Ok(segments)
}

#[derive(Default)]
struct ScanState {
    in_ml_basic: bool,
    in_ml_literal: bool,
    bracket_depth: usize,
}

impl ScanState {
    fn is_neutral(&self) -> bool {
        !self.in_ml_basic && !self.in_ml_literal && self.bracket_depth == 0
    }

    /// Advance multiline-string and bracket state across a single TOML line.
    fn scan_line(&mut self, line: &str) {
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0usize;
        let mut in_basic = false;
        let mut in_literal = false;
        let mut escaped = false;

        while i < chars.len() {
            let ch = chars[i];
            if self.in_ml_basic {
                if escaped {
                    escaped = false;
                    i += 1;
                } else if ch == '\\' {
                    escaped = true;
                    i += 1;
                } else if i + 2 < chars.len()
                    && chars[i] == '"'
                    && chars[i + 1] == '"'
                    && chars[i + 2] == '"'
                {
                    self.in_ml_basic = false;
                    i += 3;
                } else {
                    i += 1;
                }
            } else if self.in_ml_literal {
                if i + 2 < chars.len()
                    && chars[i] == '\''
                    && chars[i + 1] == '\''
                    && chars[i + 2] == '\''
                {
                    self.in_ml_literal = false;
                    i += 3;
                } else {
                    i += 1;
                }
            } else if in_basic {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_basic = false;
                }
                i += 1;
            } else if in_literal {
                if ch == '\'' {
                    in_literal = false;
                }
                i += 1;
            } else {
                if ch == '#' {
                    break;
                }
                if i + 2 < chars.len()
                    && chars[i] == '"'
                    && chars[i + 1] == '"'
                    && chars[i + 2] == '"'
                {
                    self.in_ml_basic = true;
                    i += 3;
                    continue;
                }
                if i + 2 < chars.len()
                    && chars[i] == '\''
                    && chars[i + 1] == '\''
                    && chars[i + 2] == '\''
                {
                    self.in_ml_literal = true;
                    i += 3;
                    continue;
                }
                match ch {
                    '"' => in_basic = true,
                    '\'' => in_literal = true,
                    '[' | '{' => self.bracket_depth += 1,
                    ']' | '}' => self.bracket_depth = self.bracket_depth.saturating_sub(1),
                    _ => {}
                }
                i += 1;
            }
        }
    }
}

fn parse_sections(text: &str, path_label: &str) -> Result<Vec<Section>> {
    let mut sections: Vec<Section> = Vec::new();
    let mut state = ScanState::default();

    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        let line_no = idx + 1;

        if state.is_neutral() {
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.starts_with('[') {
                let segments = parse_table_header(trimmed, line_no, path_label)?;
                sections.push(Section {
                    segments,
                    start_line: idx,
                    content_end_line: idx,
                });
                continue;
            }
            if !trimmed.contains('=') {
                return Err(anyhow!(
                    "{path_label} is not valid TOML (expected key = value on line {line_no}); merge [model_providers.{PROVIDER_NAME}] manually"
                ));
            }
            if let Some(sec) = sections.last_mut() {
                sec.content_end_line = idx;
            }
            state.scan_line(line);
        } else {
            if let Some(sec) = sections.last_mut() {
                sec.content_end_line = idx;
            }
            state.scan_line(line);
        }
    }

    if !state.is_neutral() {
        return Err(anyhow!(
            "{path_label} is not valid TOML (unterminated multiline string or bracketed value)"
        ));
    }

    Ok(sections)
}

/// Merge `provider_block` into `existing` TOML text, replacing only
/// `[model_providers.cuttle]` (and any `[model_providers.cuttle.*]` subtables).
/// Returns `(merged_text, existed_before)`.
pub fn merge_provider_toml(
    existing: &str,
    provider_block: &str,
    path_label: &str,
) -> Result<(String, bool)> {
    let sections = parse_sections(existing, path_label)?;
    let cuttle_secs: Vec<&Section> = sections
        .iter()
        .filter(|s| is_cuttle_section(&s.segments))
        .collect();

    if cuttle_secs.is_empty() {
        if existing.trim().is_empty() {
            return Ok((format!("{provider_block}\n"), false));
        }
        let base = existing.trim_end_matches(['\r', '\n']);
        return Ok((format!("{base}\n\n{provider_block}\n"), false));
    }

    let lines: Vec<&str> = existing.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 8);
    let mut i = 0usize;
    let first = cuttle_secs[0];

    while i < lines.len() {
        if i == first.start_line {
            for bl in provider_block.lines() {
                out.push(bl.to_string());
            }
            i = first.content_end_line + 1;
            continue;
        }
        if let Some(extra) = cuttle_secs.iter().skip(1).find(|s| s.start_line == i) {
            // Drop any orphaned `[model_providers.cuttle.*]` subtable and a
            // single preceding blank separator line if we created one.
            if out.last().is_some_and(|l| l.trim().is_empty()) {
                out.pop();
            }
            i = extra.content_end_line + 1;
            continue;
        }
        out.push(lines[i].to_string());
        i += 1;
    }

    let mut result = out.join("\n");
    if !result.is_empty() {
        result.push('\n');
    }
    Ok((result, true))
}

/// Remove `[model_providers.cuttle]` (and any `[model_providers.cuttle.*]`
/// subtables) from `existing` TOML text. Returns `(updated_text, removed)`.
pub fn remove_provider_toml(existing: &str, path_label: &str) -> Result<(String, bool)> {
    let sections = parse_sections(existing, path_label)?;
    let cuttle_secs: Vec<&Section> = sections
        .iter()
        .filter(|s| is_cuttle_section(&s.segments))
        .collect();

    if cuttle_secs.is_empty() {
        return Ok((existing.to_string(), false));
    }

    let lines: Vec<&str> = existing.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;

    while i < lines.len() {
        if let Some(sec) = cuttle_secs.iter().find(|s| s.start_line == i) {
            i = sec.content_end_line + 1;
            // Collapse redundant blank lines right after the removed section.
            while i < lines.len() && lines[i].trim().is_empty() {
                if out.is_empty() || out.last().is_some_and(|l| l.trim().is_empty()) {
                    i += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        out.push(lines[i].to_string());
        i += 1;
    }

    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }

    let mut result = out.join("\n");
    if !result.is_empty() {
        result.push('\n');
    }
    Ok((result, true))
}

/// True when `config.toml` defines `[model_providers.cuttle]` pointing at this
/// site's gateway URL.
pub fn is_configured(site: &Site, path: Option<&Path>) -> bool {
    let path = path.map(Path::to_path_buf).unwrap_or_else(config_path);
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(sections) = parse_sections(&text, &path.display().to_string()) else {
        return false;
    };
    let raw_url = gateway_v1_url(site);
    let expected_double = toml_escape(&raw_url);
    let expected_single = format!("'{raw_url}'");
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    sections
        .iter()
        .filter(|s| s.segments.len() == 2 && is_cuttle_section(&s.segments))
        .any(|sec| {
            lines[sec.start_line..=sec.content_end_line].iter().any(|l| {
                let trimmed = l.trim();
                let Some((k, v)) = trimmed.split_once('=') else {
                    return false;
                };
                if k.trim() != "base_url" {
                    return false;
                }
                let val = v.trim();
                for expected in [&expected_double, &expected_single] {
                    if let Some(rest) = val.strip_prefix(expected.as_str()) {
                        let rest = rest.trim();
                        if rest.is_empty() || rest.starts_with('#') {
                            return true;
                        }
                    }
                }
                false
            })
        })
}

pub fn install(
    site: &Site,
    path: Option<&Path>,
    dry_run: bool,
) -> Result<CodexInstallResult> {
    let path = path.map(Path::to_path_buf).unwrap_or_else(config_path);
    let url = gateway_v1_url(site);
    let block = render_provider_block(site);

    let file_existed = path.exists();
    let existing = if file_existed {
        fs::read_to_string(&path)?
    } else {
        String::new()
    };

    let (merged, existed_section) =
        merge_provider_toml(&existing, &block, &path.display().to_string())?;

    if file_existed && merged == existing {
        return Ok(CodexInstallResult {
            actions: vec![format!(
                "codex provider '{PROVIDER_NAME}' already up to date in {}",
                path.display()
            )],
            backups: Vec::new(),
            path,
            url,
            changed: false,
        });
    }

    let mut actions = vec![format!(
        "{} provider '{PROVIDER_NAME}' in {}",
        if existed_section { "replace" } else { "add" },
        path.display()
    )];
    let mut backups = Vec::new();
    if !dry_run {
        if file_existed {
            backups.push(backup_before_write(&path, "cuttle")?);
        }
        write_atomic_text(&path, &merged)?;
        actions.push(format!("wrote {}", path.display()));
    }

    Ok(CodexInstallResult {
        path,
        actions,
        backups,
        url,
        changed: true,
    })
}

pub fn uninstall(path: Option<&Path>) -> Result<bool> {
    let path = path.map(Path::to_path_buf).unwrap_or_else(config_path);
    if !path.exists() {
        return Ok(false);
    }
    let existing = fs::read_to_string(&path)?;
    let (updated, removed) = remove_provider_toml(&existing, &path.display().to_string())?;
    if removed {
        backup_before_write(&path, "cuttle-removing")?;
        write_atomic_text(&path, &updated)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::Site;

    fn site_with(models_yaml: &str) -> Site {
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(&format!(
            "version: 2\nname: test-cluster\nhosts: {{}}\nmodels:\n{models_yaml}\nrouting:\n  tiers:\n    normal: []\n"
        ))
        .unwrap();
        Site::from_value("cluster.yaml", raw).unwrap()
    }

    #[test]
    fn protected_gateway_headers_are_rendered_for_each_provider() {
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(
            "name: test\nmodels: {}\nhosts: {}\nrouting: {api_key: router-test}\n",
        ).unwrap()).unwrap();
        assert!(render_provider_block(&site).contains("\"x-api-key\" = \"router-test\""));
        assert_eq!(crate::render::render_opencode(&site)["provider"]["litellm"]["options"]["headers"]["x-api-key"], "router-test");
        assert_eq!(crate::render::render_pi(&site)["providers"]["gateway"]["headers"]["x-api-key"], "router-test");
        assert!(!render_provider_block(&site_with("  {}")).contains("x-api-key"));
    }

    // (d) The `auto` card for Codex is a TOML comment (the only harness
    // format here that can carry one): it must name the gateway and state
    // only capabilities the site actually derives -- widest context and
    // the vision-capable models.
    #[test]
    fn auto_comment_names_gateway_and_advertises_capabilities() {
        let site = site_with(
            "  gemma-3-27b:\n    memory_gb: 20\n    placements:\n    - host: studio\n      backend: omlx\n      model_id: gemma-3-27b\n      context: 131072\n\
             \x20 text-only:\n    memory_gb: 8\n    placements:\n    - host: studio\n      backend: omlx\n      model_id: text-only\n",
        );
        let block = render_provider_block(&site);
        assert!(block.contains("Cuttle Gateway"), "{block}");
        assert!(block.contains("auto"), "{block}");
        assert!(block.contains("context up to 131072"), "{block}");
        assert!(block.contains("vision: gemma-3-27b"), "{block}");
        // Every added line must be a TOML comment or provider key.
        for line in block.lines() {
            assert!(
                line.is_empty() || line.starts_with('#') || line.starts_with('[') || line.contains('='),
                "non-comment line in capability header: {line}"
            );
        }
    }

    // With nothing derivable the block still names the gateway but claims
    // no capabilities.
    #[test]
    fn auto_comment_claims_nothing_undeclared() {
        let site = site_with(
            "  totally-unnamed-gguf:\n    placements:\n    - host: h\n      backend: b\n      model_id: totally-unnamed-gguf\n",
        );
        let block = render_provider_block(&site);
        assert!(block.contains("Cuttle Gateway"), "{block}");
        assert!(!block.contains("context up to"), "{block}");
        assert!(!block.contains("vision:"), "{block}");
    }
}
