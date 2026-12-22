//! `cuttle upgrade`: fetch a prebuilt release binary, verify it, and swap it
//! into place with a rollback copy.
//!
//! The release workflow publishes, per target, a `cuttle-<version>-<target>.tar.gz`
//! containing the `cuttle` binary, plus a `SHA256SUMS` file over every archive.

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use tar::Archive;

pub const DEFAULT_REPO: &str = "saman-mb/cuttle";
pub const DEFAULT_API: &str = "https://api.github.com";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SUMS_ASSET: &str = "SHA256SUMS";

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    #[serde(default)]
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    #[serde(default)]
    pub tag_name: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// Where to look. Overridable so tests can point at a local server.
#[derive(Debug, Clone)]
pub struct Settings {
    pub repo: String,
    pub api_base: String,
}

impl Settings {
    pub fn from_env() -> Self {
        let repo = std::env::var("CUTTLE_REPO")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_REPO.to_string());
        let api_base = std::env::var("CUTTLE_UPGRADE_API")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API.to_string());
        Self {
            repo,
            api_base: api_base.trim_end_matches('/').to_string(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Pin a release, with or without the leading `v`.
    pub version: Option<String>,
    /// Only report whether a newer release exists.
    pub check: bool,
    /// Restore the binary saved by the last upgrade.
    pub rollback: bool,
}

#[derive(Debug, Clone)]
pub enum Report {
    UpToDate {
        current: String,
    },
    NewerAvailable {
        current: String,
        latest: String,
    },
    Installed {
        from: String,
        to: String,
        backup: PathBuf,
    },
    RolledBack {
        restored: PathBuf,
        version: String,
    },
}

const RELEASE_TARGETS: &[(&str, &str, &str)] = &[
    ("macos", "aarch64", "aarch64-apple-darwin"),
    ("linux", "x86_64", "x86_64-unknown-linux-gnu"),
    ("linux", "aarch64", "aarch64-unknown-linux-gnu"),
];

/// The release target triple for this machine, when we publish for it.
pub fn target_triple() -> Option<&'static str> {
    RELEASE_TARGETS.iter().find_map(|&(os, arch, triple)| {
        (os == std::env::consts::OS && arch == std::env::consts::ARCH).then_some(triple)
    })
}

pub(crate) fn supported_target(triple: &str) -> bool {
    RELEASE_TARGETS.iter().any(|&(_, _, t)| t == triple)
}

pub fn asset_name(version: &str, triple: &str) -> String {
    format!("cuttle-{}-{triple}.tar.gz", version.trim_start_matches('v'))
}

/// Direct release download URL for a pinned asset (issue #104: the
/// coordinator's `/bootstrap.sh` embeds it; the API-based `fetch_release`
/// path is not usable from a plain shell script). GitHub redirects release
/// asset URLs to the CDN.
pub fn release_download_url(version: &str, asset: &str) -> String {
    format!(
        "https://github.com/{DEFAULT_REPO}/releases/download/v{}/{}",
        version.trim_start_matches('v'),
        asset
    )
}

pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let raw = s.trim().trim_start_matches('v');
    let core = raw.split(['-', '+']).next().unwrap_or(raw);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn compare_versions(a: &str, b: &str) -> Ordering {
    match (parse_version(a), parse_version(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => a.trim_start_matches('v').cmp(b.trim_start_matches('v')),
    }
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    compare_versions(candidate, current) == Ordering::Greater
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .user_agent(format!("cuttle-upgrade/{VERSION}"))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .context("building HTTP client")
}

pub async fn fetch_release(settings: &Settings, version: Option<&str>) -> Result<Release> {
    let url = match version {
        Some(v) => format!(
            "{}/repos/{}/releases/tags/v{}",
            settings.api_base,
            settings.repo,
            v.trim_start_matches('v')
        ),
        None => format!(
            "{}/repos/{}/releases/latest",
            settings.api_base, settings.repo
        ),
    };
    let resp = client()?
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("querying {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!(
            "GitHub release lookup failed (HTTP {}): {}",
            status.as_u16(),
            body.lines().next().unwrap_or("")
        );
    }
    resp.json::<Release>()
        .await
        .with_context(|| format!("decoding release metadata from {url}"))
}

pub fn find_asset<'a>(release: &'a Release, name: &str) -> Option<&'a ReleaseAsset> {
    release.assets.iter().find(|a| a.name == name)
}

/// Parse `sha256sum` output: `<hex>  <name>` (also accepts a single space).
pub fn parse_sums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches('*');
            let mut parts = line.split_whitespace();
            let hash = parts.next()?.to_string();
            let name = parts.next()?.trim_start_matches('*').to_string();
            Some((name, hash))
        })
        .collect()
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<()> {
    let actual = hex::encode(Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        bail!("checksum mismatch: expected {expected_hex}, got {actual}")
    }
}

pub fn extract_binary(tar_gz: &[u8]) -> Result<Vec<u8>> {
    let mut archive = Archive::new(GzDecoder::new(tar_gz));
    for entry in archive.entries().context("reading release archive")? {
        let mut entry = entry.context("reading release archive entry")?;
        let path = entry.path().context("reading archive entry name")?;
        let is_cuttle = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "cuttle");
        if is_cuttle && entry.header().entry_type().is_file() {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .context("reading cuttle binary from archive")?;
            if buf.is_empty() {
                bail!("release archive contains an empty cuttle binary");
            }
            return Ok(buf);
        }
    }
    bail!("release archive does not contain a `cuttle` binary")
}

/// Minimal download progress line (issue #86: `cuttle upgrade` was silent
/// during the archive download). Renders only on a TTY — `None` off a TTY
/// means the caller prints nothing, which is what the non-TTY branch tests.
/// Bytes/total formatting reuses `model_get::format_bytes`, the same helper
/// the `model get` progress line uses.
fn progress_line(
    label: &str,
    downloaded: u64,
    total: Option<u64>,
    bytes_per_sec: f64,
    is_tty: bool,
) -> Option<String> {
    if !is_tty {
        return None;
    }
    let pct = match total {
        Some(t) if t > 0 => (downloaded.saturating_mul(100) / t).min(100),
        _ => 0,
    };
    let size = match total {
        Some(t) => format!(
            "{}/{}",
            crate::model_get::format_bytes(downloaded),
            crate::model_get::format_bytes(t)
        ),
        None => crate::model_get::format_bytes(downloaded),
    };
    let rate = if bytes_per_sec > 0.0 {
        format!(" ({}/s)", crate::model_get::format_bytes(bytes_per_sec as u64))
    } else {
        String::new()
    };
    Some(format!("[{pct:>3}%] {label} {size}{rate}"))
}

async fn download(url: &str) -> Result<Vec<u8>> {
    let resp = client()?
        .get(url)
        .send()
        .await
        .with_context(|| format!("downloading {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("download failed (HTTP {}) for {url}", status.as_u16());
    }
    let total = resp.content_length();
    let is_tty = std::io::stdout().is_terminal();
    let label = url.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(url);
    let mut stream = resp;
    let mut bytes: Vec<u8> = Vec::with_capacity(total.unwrap_or(0) as usize);
    let started = std::time::Instant::now();
    let mut last_render = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or_else(std::time::Instant::now);
    while let Some(chunk) = stream.chunk().await.with_context(|| format!("reading {url}"))? {
        bytes.extend_from_slice(&chunk);
        if is_tty && last_render.elapsed() >= std::time::Duration::from_millis(100) {
            let rate =
                bytes.len() as f64 / started.elapsed().as_secs_f64().max(0.001);
            if let Some(line) = progress_line(label, bytes.len() as u64, total, rate, true) {
                print!("\r{line:<78}");
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
            last_render = std::time::Instant::now();
        }
    }
    if is_tty {
        let rate = bytes.len() as f64 / started.elapsed().as_secs_f64().max(0.001);
        if let Some(line) = progress_line(label, bytes.len() as u64, total, rate, true) {
            print!("\r{line:<78}");
        }
        println!();
    }
    Ok(bytes)
}

/// Run `<binary> --version` and require the expected version in its output.
pub fn verify_binary(binary: &Path, expected: &str) -> Result<()> {
    let out = Command::new(binary)
        .arg("--version")
        .output()
        .with_context(|| format!("running {} --version", binary.display()))?;
    let expected = expected.trim_start_matches('v');
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        bail!(
            "new binary exited with {} for --version: {}",
            out.status,
            text.trim()
        );
    }
    if !text.contains(expected) {
        bail!(
            "new binary reports {:?}, expected version {expected}",
            text.trim()
        );
    }
    Ok(())
}

/// Write `bytes` to a temporary file in `dir`, mark it executable, and return it.
fn write_temp(dir: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let temp = dir.join(format!(".cuttle-upgrade-{}.tmp", std::process::id()));
    fs::write(&temp, bytes).with_context(|| format!("writing {}", temp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("marking {} executable", temp.display()))?;
    }
    Ok(temp)
}

pub fn prev_path(exe: &Path) -> PathBuf {
    let name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cuttle");
    exe.with_file_name(format!("{name}.prev"))
}

/// Verify the new binary, back up the current one to `cuttle.prev`, then
/// atomically rename the new binary over the old path.
pub fn replace_binary(exe: &Path, new_bytes: &[u8], expected_version: &str) -> Result<PathBuf> {
    let dir = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = write_temp(dir, new_bytes)?;
    let cleanup = |temp: &Path| {
        let _ = fs::remove_file(temp);
    };
    if let Err(e) = verify_binary(&temp, expected_version) {
        cleanup(&temp);
        return Err(e).context("refusing to install a binary that does not run");
    }

    let prev = prev_path(exe);
    if exe.exists() {
        if let Err(e) = fs::copy(exe, &prev) {
            cleanup(&temp);
            return Err(e).with_context(|| format!("backing up {}", exe.display()));
        }
    }
    if let Err(e) = fs::rename(&temp, exe) {
        cleanup(&temp);
        return Err(e).with_context(|| format!("replacing {}", exe.display()));
    }
    Ok(prev)
}

/// Restore `cuttle.prev` over the current binary.
pub fn rollback(exe: &Path) -> Result<(PathBuf, String)> {
    let prev = prev_path(exe);
    if !prev.exists() {
        bail!(
            "no previous binary at {} — nothing to roll back to",
            prev.display()
        );
    }
    let out = Command::new(&prev)
        .arg("--version")
        .output()
        .with_context(|| format!("running {}", prev.display()))?;
    if !out.status.success() {
        bail!("previous binary at {} does not run", prev.display());
    }
    let version = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let version = version
        .split_whitespace()
        .find(|s| s.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or("unknown")
        .to_string();

    let dir = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let bytes = fs::read(&prev).with_context(|| format!("reading {}", prev.display()))?;
    let temp = write_temp(dir, &bytes)?;
    if let Err(e) = fs::rename(&temp, exe) {
        let _ = fs::remove_file(&temp);
        return Err(e).with_context(|| format!("restoring {}", exe.display()));
    }
    let _ = fs::remove_file(&prev);
    Ok((exe.to_path_buf(), version))
}

/// True when the binary lives in a cargo install root (`~/.cargo/bin`).
pub fn is_cargo_install(exe: &Path) -> bool {
    exe.to_string_lossy().contains(".cargo/bin")
        || exe.to_string_lossy().contains(".cargo\\bin")
}

fn in_cargo_install_message(exe: &Path) -> String {
    format!(
        "{} is a cargo install; cuttle will not replace it.\n  \
         upgrade with: cargo install cuttle-local-llm --force\n  \
         (prebuilt binaries are for release archives, not cargo installs)",
        exe.display()
    )
}

pub async fn run(
    opts: &Options,
    exe: &Path,
    current: &str,
    settings: &Settings,
) -> Result<Report> {
    if opts.rollback {
        if is_cargo_install(exe) {
            bail!(in_cargo_install_message(exe));
        }
        let (restored, version) = rollback(exe)?;
        return Ok(Report::RolledBack { restored, version });
    }

    if is_cargo_install(exe) {
        bail!(in_cargo_install_message(exe));
    }

    let triple = target_triple().context(
        "no prebuilt cuttle release for this platform (macOS arm64, Linux x86_64/arm64 only)",
    )?;

    let release = fetch_release(settings, opts.version.as_deref()).await?;
    if release.tag_name.is_empty() {
        bail!("release metadata has no tag_name");
    }
    let latest = release.tag_name.trim_start_matches('v').to_string();

    if opts.check {
        return if is_newer(&latest, current) {
            Ok(Report::NewerAvailable {
                current: current.to_string(),
                latest,
            })
        } else {
            Ok(Report::UpToDate {
                current: current.to_string(),
            })
        };
    }

    if !is_newer(&latest, current) {
        return Ok(Report::UpToDate {
            current: current.to_string(),
        });
    }

    let archive_name = asset_name(&latest, triple);
    let archive = find_asset(&release, &archive_name).with_context(|| {
        format!(
            "release v{latest} has no asset {archive_name} (assets: {})",
            release
                .assets
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let sums = find_asset(&release, SUMS_ASSET)
        .with_context(|| format!("release v{latest} has no {SUMS_ASSET} file"))?;

    let sums_text = String::from_utf8(download(&sums.browser_download_url).await?)
        .context("SHA256SUMS is not UTF-8")?;
    let expected = parse_sums(&sums_text)
        .into_iter()
        .find(|(name, _)| name == &archive_name)
        .map(|(_, hash)| hash)
        .with_context(|| format!("{SUMS_ASSET} has no entry for {archive_name}"))?;

    let tar_gz = download(&archive.browser_download_url).await?;
    verify_sha256(&tar_gz, &expected)
        .with_context(|| format!("verifying {archive_name}; current binary left untouched"))?;

    let binary = extract_binary(&tar_gz)?;
    let backup = replace_binary(exe, &binary, &latest)?;

    Ok(Report::Installed {
        from: current.to_string(),
        to: latest,
        backup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_progress_renders_nothing_off_tty() {
        assert_eq!(progress_line("cuttle-v9.9.9-x.tar.gz", 1024, Some(4096), 512.0, false), None);
    }

    #[test]
    fn upgrade_progress_tty_line_shows_bytes_total_and_rate() {
        let line = progress_line("cuttle-v9.9.9-x.tar.gz", 2048, Some(4096), 1024.0, true).unwrap();
        assert!(line.contains("50%"), "{line}");
        assert!(line.contains("2.0 KiB"), "{line}");
        assert!(line.contains("4.0 KiB"), "{line}");
        assert!(line.contains("1.0 KiB/s"), "{line}");
    }

    #[test]
    fn upgrade_progress_tty_line_without_content_length_shows_bytes_only() {
        let line = progress_line("SHA256SUMS", 512, None, 0.0, true).unwrap();
        assert!(line.contains("512 B"), "{line}");
        assert!(!line.contains('/'), "{line}");
        assert!(!line.contains("/s)"), "{line}");
    }
}
