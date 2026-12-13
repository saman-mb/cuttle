// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::FitLevel;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Core Verdicts & Refusal Errors
// ---------------------------------------------------------------------------

/// Serializable fit verdict mirroring `llmfit_core::fit::FitLevel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FitVerdict {
    Perfect,
    Good,
    Marginal,
    TooTight,
}

impl FitVerdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            FitVerdict::Perfect => "Perfect",
            FitVerdict::Good => "Good",
            FitVerdict::Marginal => "Marginal",
            FitVerdict::TooTight => "TooTight",
        }
    }

    pub fn is_viable(&self) -> bool {
        *self != FitVerdict::TooTight
    }
}

impl std::fmt::Display for FitVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<FitLevel> for FitVerdict {
    fn from(level: FitLevel) -> Self {
        match level {
            FitLevel::Perfect => FitVerdict::Perfect,
            FitLevel::Good => FitVerdict::Good,
            FitLevel::Marginal => FitVerdict::Marginal,
            FitLevel::TooTight => FitVerdict::TooTight,
        }
    }
}

/// Explicit refusal returned when the bandwidth gate or model metadata gate
/// prevents safe automatic ranking or placement.
#[derive(Debug, Clone, PartialEq, Error, Serialize, Deserialize)]
#[error("{reason}")]
pub struct FitRefusal {
    pub host: String,
    pub reason: String,
    pub detected_fallback_gbps: Option<f64>,
}
