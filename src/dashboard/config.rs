use chrono::Local;
use serde_yaml_ng::Value as YamlValue;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::schema::{validate_site, Site};

#[derive(Debug, Error)]
#[error("{}", .0.join("\n"))]
pub struct ConfigError(pub Vec<String>);

#[derive(Debug, Clone)]
pub struct ReadConfig {
    pub path: PathBuf,
    pub yaml: String,
    pub data: YamlValue,
}

pub fn read_config(path: impl AsRef<Path>) -> Result<ReadConfig, ConfigError> {
    let p = path.as_ref();
    let text = fs::read_to_string(p).map_err(|e| ConfigError(vec![e.to_string()]))?;
    let data: YamlValue = serde_yaml_ng::from_str(&text)
        .map_err(|e| ConfigError(vec![format!("YAML parse error: {e}")]))?;
    if !data.is_mapping() {
        return Err(ConfigError(vec![
            "site file must be a YAML mapping".to_string()
        ]));
    }
    Ok(ReadConfig {
        path: p.to_path_buf(),
        yaml: text,
        data,
    })
}

pub fn parse_and_validate(path: impl AsRef<Path>, text: &str) -> Result<YamlValue, ConfigError> {
    let data: YamlValue = serde_yaml_ng::from_str(text)
        .map_err(|e| ConfigError(vec![format!("YAML parse error: {e}")]))?;
    if !data.is_mapping() {
        return Err(ConfigError(vec![
            "site file must be a YAML mapping".to_string()
        ]));
    }
    let site = Site::from_value(path.as_ref(), data.clone())
        .map_err(|e| ConfigError(vec![e.0]))?;
    let errors = validate_site(&site);
    if !errors.is_empty() {
        return Err(ConfigError(errors));
    }
    Ok(data)
}

pub fn dump_config(data: &YamlValue) -> Result<String, ConfigError> {
    serde_yaml_ng::to_string(data).map_err(|e| ConfigError(vec![e.to_string()]))
}

pub fn backup_config(path: impl AsRef<Path>) -> Option<PathBuf> {
    let p = path.as_ref();
    if !p.exists() {
        return None;
    }
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let folder = std::env::var("CUTTLE_BACKUP_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            p.parent()
                .filter(|par| !par.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        });
    let _ = fs::create_dir_all(&folder);
    let base_name = p.file_name().and_then(|s| s.to_str()).unwrap_or("cluster.yaml");
    let backup = folder.join(format!("{base_name}.bak.{stamp}"));
    let _ = fs::copy(p, &backup);

    let prefix = format!("{base_name}.bak.");
    if let Ok(entries) = fs::read_dir(&folder) {
        let mut backups: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|bp| {
                bp.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .collect();
        backups.sort();
        if backups.len() > 10 {
            for old in &backups[..backups.len() - 10] {
                let _ = fs::remove_file(old);
            }
        }
    }
    Some(backup)
}

pub fn write_config(path: impl AsRef<Path>, text: &str) -> std::io::Result<Option<PathBuf>> {
    let p = path.as_ref();
    let backup = backup_config(p);
    // Write in place: atomic rename over a Docker bind-mounted file fails with EBUSY.
    fs::write(p, text)?;
    Ok(backup)
}

pub fn structure_changed(old: &YamlValue, new: &YamlValue) -> bool {
    let keys = ["models", "hosts", "gateway", "classifier"];
    keys.iter().any(|k| {
        let ov = old.get(*k);
        let nv = new.get(*k);
        ov != nv
    })
}
