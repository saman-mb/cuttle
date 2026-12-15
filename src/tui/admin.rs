//! Admin — harness sync panel and gateway key management (`A` in `cuttle top`).
//!
//! Two panes: the harness sync pane shows what `render_all` would emit for
//! each managed harness (Pi, OpenCode) by comparing the rendered JSON against
//! the on-disk file in `<cluster dir>/rendered`, and offers a per-harness sync
//! that rewrites only that harness's file. The gateway key pane shows the
//! resolved master key masked, with its resolution source, and a reveal toggle.
//! Codex has no `render_*` slice in `src/render.rs`, so its card is a permanent
//! "not managed" state rather than invented rendering.
//!
//! The litellm/controller slices are never written from here — sync writes only
//! `harness-pi.json` / `harness-opencode.json`.

use std::path::{Path, PathBuf};

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use crate::render::{render_opencode, render_pi};
use crate::schema::{load_and_validate, MasterKeySource, Site};
use crate::tui::app::CuttleApp;
use crate::tui::theme::{color_or_reset, Token};

/// Directory `render_all` writes its slices into, next to the cluster file
/// (same convention as `cuttle render` and `apply_rendered_cluster`).
pub fn rendered_dir(cluster_path: &Path) -> PathBuf {
    cluster_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("rendered")
}

/// The harnesses the admin screen knows about, in card order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    Pi,
    Opencode,
    Codex,
}

impl Harness {
    pub const ALL: [Harness; 3] = [Harness::Pi, Harness::Opencode, Harness::Codex];

    pub fn name(self) -> &'static str {
        match self {
            Harness::Pi => "Pi",
            Harness::Opencode => "OpenCode",
            Harness::Codex => "Codex",
        }
    }

    /// The rendered slice file this harness maps to. Codex has none — there is
    /// no `render_codex` in src/render.rs, so the card stays "not managed".
    pub fn target_file(self) -> Option<&'static str> {
        match self {
            Harness::Pi => Some("harness-pi.json"),
            Harness::Opencode => Some("harness-opencode.json"),
            Harness::Codex => None,
        }
    }

    /// The rendered JSON document for this harness, exactly as `render_all`
    /// would serialize it. `None` for unmanaged harnesses.
    pub fn render_doc(self, site: &Site) -> Option<serde_json::Value> {
        match self {
            Harness::Pi => Some(render_pi(site)),
            Harness::Opencode => Some(render_opencode(site)),
            Harness::Codex => None,
        }
    }
}

/// Status of a harness card: does the on-disk file match what render would
/// emit right now?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessStatus {
    /// On-disk file is byte-identical to the rendered slice.
    InSync,
    /// On-disk file differs from (or is missing) — sync would rewrite it.
    WouldChange,
    /// No render slice exists for this harness; it is not managed here.
    Unmanaged,
}

impl HarnessStatus {
    pub fn label(self) -> &'static str {
        match self {
            HarnessStatus::InSync => "ok",
            HarnessStatus::WouldChange => "would change",
            HarnessStatus::Unmanaged => "not managed",
        }
    }
}

/// Pure status logic: compare the rendered text (pretty JSON + trailing
/// newline, exactly what `render_all`'s `write_json` writes) against the
/// on-disk file contents, if any.
pub fn harness_status(rendered_text: &str, on_disk: Option<&str>) -> HarnessStatus {
    match on_disk {
        Some(disk) if disk == rendered_text => HarnessStatus::InSync,
        _ => HarnessStatus::WouldChange,
    }
}

/// Serialize a rendered doc the same way `render_all`'s `write_json` does:
/// pretty JSON plus a trailing newline.
pub fn harness_file_text(doc: &serde_json::Value) -> String {
    let mut text = serde_json::to_string_pretty(doc).unwrap_or_default();
    text.push('\n');
    text
}

/// Write one harness slice to disk. Never touches litellm/controller slices.
pub fn sync_harness(site: &Site, harness: Harness, outdir: &Path) -> std::io::Result<PathBuf> {
    let file = harness.target_file().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a managed harness", harness.name()),
        )
    })?;
    let doc = harness
        .render_doc(site)
        .expect("managed harness always renders");
    std::fs::create_dir_all(outdir)?;
    let path = outdir.join(file);
    std::fs::write(&path, harness_file_text(&doc))?;
    Ok(path)
}

/// Mask a gateway key: first 8 chars + ellipsis + last 4 chars.
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 12 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// Human label for where the resolved key came from.
pub fn source_label(source: MasterKeySource) -> &'static str {
    match source {
        MasterKeySource::Env => "env (CUTTLE_MASTER_KEY)",
        MasterKeySource::File => "file (~/.cuttle/master.key)",
        MasterKeySource::ClusterYaml => "cluster.yaml (gateway.master_key)",
    }
}

/// One harness card as shown in the sync pane.
#[derive(Debug, Clone)]
pub struct HarnessCard {
    pub harness: Harness,
    pub target: PathBuf,
    pub status: HarnessStatus,
}

/// Build the card list for the current site + rendered dir. File I/O happens
/// here (render path stays pure via `harness_status`).
pub fn harness_cards(site: &Site, outdir: &Path) -> Vec<HarnessCard> {
    Harness::ALL
        .iter()
        .map(|h| {
            let target = outdir.join(h.target_file().unwrap_or("(none)"));
            let status = match (h.target_file(), h.render_doc(site)) {
                (Some(file), Some(doc)) => {
                    let rendered = harness_file_text(&doc);
                    let on_disk = std::fs::read_to_string(outdir.join(file)).ok();
                    harness_status(&rendered, on_disk.as_deref())
                }
                _ => HarnessStatus::Unmanaged,
            };
            HarnessCard {
                harness: *h,
                target,
                status,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn styled(d: crate::tui::theme::ColorDepth, tok: Token, text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(color_or_reset(tok, d)))
}

pub fn render_admin(app: &CuttleApp, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    frame.render_widget(
        Paragraph::new("").style(Style::default().bg(color_or_reset(Token::Ink, d))),
        area,
    );

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);

    render_harness_pane(app, frame, cols[0]);
    render_key_pane(app, frame, cols[1]);
}

fn render_harness_pane(app: &CuttleApp, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let mut lines: Vec<Line> = Vec::new();
    match app.cluster_path.as_deref() {
        Some(path) => match load_and_validate(path) {
            Ok(site) => {
                let cards = harness_cards(&site, &rendered_dir(path));
                for card in &cards {
                    let (tok, glyph) = match card.status {
                        HarnessStatus::InSync => (Token::Chroma, "●"),
                        HarnessStatus::WouldChange => (Token::Gold, "◐"),
                        HarnessStatus::Unmanaged => (Token::Muted, "○"),
                    };
                    lines.push(Line::from(vec![
                        styled(d, tok, format!("{glyph} ")),
                        styled(d, Token::Text, card.harness.name()),
                        styled(d, Token::Muted, format!("  {}", card.target.display())),
                    ]));
                    lines.push(Line::from(vec![styled(
                        d,
                        tok,
                        format!("   {}", card.status.label()),
                    )]));
                    lines.push(Line::from(""));
                }
            }
            Err(err) => {
                lines.push(Line::from(styled(
                    d,
                    Token::Magma,
                    format!("cluster.yaml unreadable: {err}"),
                )));
            }
        },
        None => {
            lines.push(Line::from(styled(
                d,
                Token::Muted,
                "no cluster context — harness sync unavailable",
            )));
        }
    }
    let block = Block::default()
        .title(" Harness Sync ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color_or_reset(Token::BorderDim, d)));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_key_pane(app: &CuttleApp, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let mut lines: Vec<Line> = Vec::new();
    match crate::schema::resolve_master_key(app.cluster_path.as_deref()) {
        Ok(resolved) => {
            let shown = if app.admin_key_revealed {
                resolved.key.clone()
            } else {
                mask_key(&resolved.key)
            };
            lines.push(Line::from(vec![
                styled(d, Token::Muted, "master key  "),
                styled(d, Token::Text, shown),
            ]));
            lines.push(Line::from(vec![
                styled(d, Token::Muted, "source        "),
                styled(d, Token::Biolume, source_label(resolved.source)),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(styled(
                d,
                Token::Muted,
                if app.admin_key_revealed {
                    "v  hide key"
                } else {
                    "v  reveal key"
                },
            )));
        }
        Err(_) => {
            lines.push(Line::from(styled(
                d,
                Token::Magma,
                "no gateway master key resolved",
            )));
            lines.push(Line::from(styled(
                d,
                Token::Muted,
                format!(
                    "set {}, run `cuttle key rotate`, \
or keep gateway.master_key in cluster.yaml",
                    crate::schema::MASTER_KEY_ENV
                ),
            )));
        }
    }
    let block = Block::default()
        .title(" Gateway Key ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color_or_reset(Token::BorderDim, d)));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}
