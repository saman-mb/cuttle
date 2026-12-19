//! Local receipts for externally verified worker probes. No inference or client startup.
use anyhow::{ensure, Result};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Action {
    Check,
    Record,
    Invalidate,
}

#[derive(Debug, Clone, Copy, ValueEnum, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Access {
    Read,
    Write,
}

#[derive(Debug, Clone, Args)]
pub struct Readiness {
    #[arg(value_enum)]
    action: Action,
    #[arg(long)]
    pub site: Option<PathBuf>,
    /// Stable client name
    #[arg(long)]
    client: String,
    /// Client, extension and effective configuration versions (never credentials)
    #[arg(long)]
    identity: String,
    /// Resolved Cuttle pool, before client-specific qualification
    #[arg(long)]
    pool: String,
    #[arg(long, value_enum)]
    access: Access,
    /// Token returned by check, required when recording a successful probe
    #[arg(long)]
    token: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    fingerprint: String,
    verified_at: i64,
    access: Access,
}

impl Receipt {
    fn covers(&self, fingerprint: &str, access: Access, now: i64) -> bool {
        self.fingerprint == fingerprint
            && now
                .checked_sub(self.verified_at)
                .is_some_and(|elapsed| (0..86400).contains(&elapsed))
            && (self.access == Access::Write || access == Access::Read)
    }
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn optional_file(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(digest(&data))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Readiness {
    pub fn run(&self, site: &Path) -> Result<Value> {
        ensure!(
            !self.client.trim().is_empty() && !self.identity.trim().is_empty(),
            "client and identity are required"
        );
        ensure!(
            self.pool.starts_with("pool/local-"),
            "expected a resolved local pool"
        );
        let cwd = std::env::current_dir()?;
        let home = crate::proc::home_dir();
        let scope = digest(&serde_json::to_vec(&(&cwd, &self.client, &self.pool))?);
        let path = home.join(".cuttle/readiness").join(format!("{scope}.json"));
        if matches!(self.action, Action::Invalidate) {
            match fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => return Ok(json!({"cached":false})),
            }
        }
        let mut files = vec![
            home.join(".agents/skills/cuttle-swarm/SKILL.md"),
            home.join(".agents/skills/cuttle-swarm/references/readiness.md"),
            cwd.join(".agents/skills/cuttle-swarm/SKILL.md"),
            cwd.join("AGENTS.md"),
        ];
        let pi = self.client == "pi";
        if pi {
            files.extend(super::pi::readiness_files(&home, &cwd));
        }
        let hashes = files
            .iter()
            .map(|p| optional_file(p))
            .collect::<Result<Vec<_>>>()?;
        let exe = std::env::current_exe()?;
        let build = fs::metadata(&exe)?.modified()?;
        let fingerprint = digest(&serde_json::to_vec(&(
            scope,
            &self.identity,
            env!("CARGO_PKG_VERSION"),
            exe,
            build,
            site.canonicalize()?,
            digest(&fs::read(site)?),
            hashes,
        ))?);
        let token = digest(&serde_json::to_vec(&(&fingerprint, self.access))?);
        let now = chrono::Utc::now().timestamp();
        if matches!(self.action, Action::Record) {
            ensure!(
                self.token.as_ref() == Some(&token),
                "missing or stale probe token, check again"
            );
            let receipt = Receipt {
                fingerprint,
                verified_at: now,
                access: self.access,
            };
            crate::router::telemetry::write_atomic(&path, &serde_json::to_vec(&receipt)?)?;
            return Ok(json!({"cached":true}));
        }
        let cached = fs::read(&path)
            .ok()
            .and_then(|data| serde_json::from_slice::<Receipt>(&data).ok())
            .is_some_and(|r| r.covers(&fingerprint, self.access, now));
        let mut result = json!({"cached":cached,"token":token});
        if pi {
            result["guidance"] = json!(super::pi::WORKER_GUIDANCE);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_expire_and_reject_clock_reversal() {
        let r = Receipt {
            fingerprint: "one".into(),
            verified_at: 10,
            access: Access::Write,
        };
        assert!(r.covers("one", Access::Read, 86409));
        assert!(!r.covers("one", Access::Write, 86410));
        assert!(!r.covers("one", Access::Read, 9));
        assert!(!r.covers("two", Access::Write, 10));
    }
}
