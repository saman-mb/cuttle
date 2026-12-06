use flate2::read::GzDecoder;
use serde::Deserialize;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use tar::Archive;
use thiserror::Error;
use zip::ZipArchive;

use crate::proc;

pub const RELEASES_API: &str = "https://api.github.com/repos/ggml-org/llama.cpp/releases";

#[derive(Debug, Error)]
#[error("{0}")]
pub struct EngineFetchError(pub String);

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    #[serde(default)]
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

pub fn engines_dir() -> PathBuf {
    proc::home_dir().join(".cuttle").join("engines")
}

pub fn pick_asset<'a>(
    assets: &'a [ReleaseAsset],
    system: &str,
    machine: &str,
) -> Result<&'a ReleaseAsset, EngineFetchError> {
    let s = system.to_lowercase();
    let m = machine.to_lowercase();
    let frag = if s == "darwin" || s == "macos" {
        if m.contains("arm") || m == "aarch64" {
            "macos-arm64"
        } else {
            "macos-x64"
        }
    } else if s == "linux" {
        if m == "x86_64" || m == "amd64" {
            "ubuntu-x64"
        } else {
            "ubuntu-arm64"
        }
    } else {
        return Err(EngineFetchError(format!(
            "no llama.cpp release binary for {system}/{machine}"
        )));
    };

    assets
        .iter()
        .find(|a| a.name.contains(frag))
        .ok_or_else(|| {
            EngineFetchError(format!(
                "no llama.cpp release binary for {system}/{machine} in this release"
            ))
        })
}

pub fn extract_llama_server_from_bytes(name: &str, blob: &[u8]) -> Result<Vec<u8>, EngineFetchError> {
    if name.ends_with(".zip") {
        let cursor = Cursor::new(blob);
        let mut archive = ZipArchive::new(cursor)
            .map_err(|_| EngineFetchError("downloaded release is not a valid zip".into()))?;
        for i in 0..archive.len() {
            let mut file = archive
                .by_index(i)
                .map_err(|e| EngineFetchError(e.to_string()))?;
            let clean = file.name().trim_end_matches('/');
            if clean.ends_with("llama-server") && !file.is_dir() {
                let mut buf = Vec::new();
                file.read_to_end(&mut buf)
                    .map_err(|e| EngineFetchError(e.to_string()))?;
                return Ok(buf);
            }
        }
        return Err(EngineFetchError(
            "no llama-server binary in the release archive".into(),
        ));
    }

    let cursor = Cursor::new(blob);
    let gz = GzDecoder::new(cursor);
    let mut tar = Archive::new(gz);
    let entries = tar
        .entries()
        .map_err(|_| EngineFetchError("downloaded release is not a valid archive".into()))?;
    for entry_res in entries {
        let mut entry =
            entry_res.map_err(|_| EngineFetchError("downloaded release is not a valid archive".into()))?;
        let path_str = entry
            .path()
            .map_err(|e| EngineFetchError(e.to_string()))?
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string();
        if path_str.ends_with("llama-server") && entry.header().entry_type().is_file() {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| EngineFetchError(e.to_string()))?;
            return Ok(buf);
        }
    }
    Err(EngineFetchError(
        "no llama-server binary in the release archive".into(),
    ))
}

pub fn install_llama_cpp_from_release(
    release: &Release,
    system: &str,
    machine: &str,
    target_dir: Option<&Path>,
    download_fn: impl FnOnce(&str) -> Result<Vec<u8>, EngineFetchError>,
) -> Result<PathBuf, EngineFetchError> {
    let asset = pick_asset(&release.assets, system, machine)?;
    let blob = download_fn(&asset.browser_download_url)?;
    let binary = extract_llama_server_from_bytes(&asset.name, &blob)?;

    let out_dir = match target_dir {
        Some(d) => d.to_path_buf(),
        None => engines_dir().join("llama-cpp"),
    };
    fs::create_dir_all(&out_dir).map_err(|e| EngineFetchError(e.to_string()))?;
    let target = out_dir.join("llama-server");
    fs::write(&target, binary).map_err(|e| EngineFetchError(e.to_string()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&target)
            .map_err(|e| EngineFetchError(e.to_string()))?
            .permissions();
        perms.set_mode(perms.mode() | 0o111);
        fs::set_permissions(&target, perms).map_err(|e| EngineFetchError(e.to_string()))?;
    }
    Ok(target)
}

pub async fn install_llama_cpp(target_dir: Option<&Path>) -> Result<PathBuf, EngineFetchError> {
    let client = reqwest::Client::builder()
        .user_agent("cuttle")
        .build()
        .map_err(|e| EngineFetchError(e.to_string()))?;
    let releases: Vec<Release> = client
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| EngineFetchError(format!("release lookup failed ({e})")))?
        .error_for_status()
        .map_err(|e| EngineFetchError(format!("release lookup failed ({e})")))?
        .json()
        .await
        .map_err(|e| EngineFetchError(format!("invalid GitHub releases JSON ({e})")))?;

    let release = releases
        .into_iter()
        .find(|r| !r.assets.is_empty())
        .ok_or_else(|| EngineFetchError("no llama.cpp releases with binary assets found".into()))?;

    let system = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let machine = std::env::consts::ARCH;
    let asset = pick_asset(&release.assets, system, machine)?;

    let blob = client
        .get(&asset.browser_download_url)
        .timeout(std::time::Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| EngineFetchError(format!("download failed ({e})")))?
        .error_for_status()
        .map_err(|e| EngineFetchError(format!("download failed ({e})")))?
        .bytes()
        .await
        .map_err(|e| EngineFetchError(format!("download failed ({e})")))?
        .to_vec();

    install_llama_cpp_from_release(&release, system, machine, target_dir, |_| Ok(blob))
}

pub fn supervised_command(binary_path: &Path) -> String {
    format!("{} --model {{model_id}} --port {{port}}", binary_path.display())
}
