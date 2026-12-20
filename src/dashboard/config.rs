use crate::cluster_edit::{self, EditLock};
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
    let path = path.as_ref();
    let _lock = EditLock::acquire(path).ok()?;
    cluster_edit::backup(path, &fs::read(path).ok()?, true).ok()
}

pub fn write_config(path: impl AsRef<Path>, text: &str) -> std::io::Result<Option<PathBuf>> {
    let path = path.as_ref();
    let _lock = EditLock::acquire(path).map_err(std::io::Error::other)?;
    parse_and_validate(path, text).map_err(std::io::Error::other)?;
    cluster_edit::write_locked(path, text, true).map_err(std::io::Error::other)
}

pub fn structure_changed(old: &YamlValue, new: &YamlValue) -> bool {
    let keys = ["models", "hosts", "gateway", "classifier"];
    keys.iter().any(|k| {
        let ov = old.get(*k);
        let nv = new.get(*k);
        ov != nv
    })
}
