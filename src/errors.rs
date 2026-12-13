//! Structured errors for the paths that fail hardest (join/enrollment first).
//!
//! A `CuttleError` is three honest facts: a machine-readable `kind`, a
//! `cause` (what actually happened), and an optional `fix` (the one action
//! that unblocks the user) plus an optional `doc` link.
//!
//! `kind` is a plain `String` for now — the failing set is still moving and
//! an enum would churn on every slice that adds a kind. Convert to an enum
//! once the kind set stabilizes.
//!
//! Pure data + rendering: no deps beyond serde, no I/O.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuttleError {
    /// Machine-readable failure class, e.g. "join_failed",
    /// "controller_unreachable", "config_invalid", "download_failed".
    pub kind: String,
    /// What happened, in the words of the underlying error.
    pub cause: String,
    /// The one action that unblocks the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    /// Pointer to longer documentation, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

impl CuttleError {
    pub fn new(
        kind: impl Into<String>,
        cause: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            cause: cause.into(),
            fix: Some(fix.into()),
            doc: None,
        }
    }

    pub fn without_fix(kind: impl Into<String>, cause: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            cause: cause.into(),
            fix: None,
            doc: None,
        }
    }

    pub fn with_doc(mut self, doc: impl Into<String>) -> Self {
        self.doc = Some(doc.into());
        self
    }

    /// kind + cause on the first line, then a `fix:` line and a `docs:` line
    /// only when present. This is what the CLI prints.
    pub fn render_human(&self) -> String {
        let mut out = format!("{}: {}", self.kind, self.cause);
        if let Some(fix) = self.fix.as_deref() {
            out.push_str(&format!("\nfix: {fix}"));
        }
        if let Some(doc) = self.doc.as_deref() {
            out.push_str(&format!("\ndocs: {doc}"));
        }
        out
    }
}

/// Display renders the human form so structured errors flow unchanged into
/// existing `eprintln!("{e}")` / `format!("{e}")` call sites.
impl std::fmt::Display for CuttleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render_human())
    }
}

/// `?` into anyhow::Result keeps working unchanged at the call sites.
impl std::error::Error for CuttleError {}

#[cfg(test)]
mod tests {
    use super::CuttleError;

    #[test]
    fn render_human_always_shows_kind_and_cause() {
        let err = CuttleError::new("join_failed", "token rejected", "re-run cuttle join");
        let text = err.render_human();
        assert!(text.starts_with("join_failed: token rejected"), "{text}");
        assert_eq!(text, "join_failed: token rejected\nfix: re-run cuttle join");
    }

    #[test]
    fn render_human_omits_fix_line_when_absent() {
        let err = CuttleError::without_fix("config_invalid", "missing token");
        let text = err.render_human();
        assert_eq!(text, "config_invalid: missing token");
        assert!(!text.contains("fix:"));
    }

    #[test]
    fn render_human_appends_docs_line_when_present() {
        let err = CuttleError::new("download_failed", "checksum mismatch", "retry")
            .with_doc("https://cuttle.example/docs/downloads");
        let text = err.render_human();
        assert!(text.contains("fix: retry"), "{text}");
        assert!(
            text.contains("docs: https://cuttle.example/docs/downloads"),
            "{text}"
        );
        // docs line comes last
        assert!(text.ends_with("docs: https://cuttle.example/docs/downloads"));
    }

    #[test]
    fn display_matches_render_human() {
        let err = CuttleError::new("controller_unreachable", "connection refused", "check URL");
        assert_eq!(err.to_string(), err.render_human());
    }

    #[test]
    fn json_round_trip_preserves_kind_cause_fix_and_doc() {
        let err = CuttleError::new("join_failed", "401 unauthorized", "re-run cuttle join")
            .with_doc("https://cuttle.example/docs/join");
        let text = serde_json::to_string(&err).unwrap();
        let back: CuttleError = serde_json::from_str(&text).unwrap();
        assert_eq!(back, err);
        // optional fields are absent from JSON when None
        let bare = CuttleError::new("join_failed", "boom", "retry");
        let raw = serde_json::to_value(&bare).unwrap();
        assert!(raw.get("fix").is_some());
        assert!(raw.get("doc").is_none());
    }

    #[test]
    fn converts_into_anyhow_via_question_mark() {
        fn inner() -> Result<(), CuttleError> {
            Err(CuttleError::new("join_failed", "boom", "retry"))
        }
        let err: anyhow::Error = inner().unwrap_err().into();
        assert!(err.to_string().contains("join_failed: boom"));
    }
}