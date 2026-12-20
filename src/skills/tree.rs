//! Only replace a complete, recognized bundle. A matching SKILL.md alone
//! is not proof of ownership of references, scripts or local notes.
use super::legacy::LEGACY;
use crate::assets::SkillsAssets;
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path};

pub(super) type Files = BTreeMap<String, Vec<u8>>;
const STAMP: &str = ".cuttle-installed";

pub(super) fn embedded(name: &str) -> Result<Files> {
    let prefix = format!("{name}/");
    let mut files = Files::new();
    for path in SkillsAssets::iter() {
        if let Some(rel) = path.strip_prefix(&prefix) {
            let asset = SkillsAssets::get(&path).context("incomplete embedded skill")?;
            files.insert(rel.to_string(), asset.data.into_owned());
        }
    }
    ensure!(files.contains_key("SKILL.md"), "unknown skill {name}");
    Ok(files)
}

fn fingerprint(files: &Files) -> String {
    let mut tree = Sha256::new();
    for (name, bytes) in files {
        tree.update(name.as_bytes());
        tree.update([0]);
        tree.update(Sha256::digest(bytes));
    }
    hex::encode(tree.finalize())
}

pub(super) fn write(dir: &Path, files: &Files) -> Result<()> {
    fs::create_dir_all(dir)?;
    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
    }
    fs::write(dir.join(STAMP), fingerprint(files))?;
    Ok(())
}

#[derive(PartialEq, Eq, Debug)]
pub(super) enum State {
    Missing,
    Current,
    Older,
    Custom,
}

pub(super) fn inspect(dir: &Path, name: &str) -> Result<State> {
    use State::*;
    match dir.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Missing),
        Err(e) => return Err(e.into()),
        Ok(m) if !m.is_dir() => return Ok(Custom),
        Ok(_) => {}
    }
    let expected = embedded(name)?;
    let mut disk = Files::new();
    let mut pending = vec![dir.to_path_buf()];
    let mut remaining = 4 * 1024 * 1024u64;
    while let Some(folder) = pending.pop() {
        for item in fs::read_dir(&folder)? {
            let item = item?;
            let path = item.path();
            let ty = item.file_type()?;
            let Some(rel) = path.strip_prefix(dir)?.to_str() else {
                return Ok(Custom);
            };
            let key = rel.replace(std::path::MAIN_SEPARATOR, "/");
            if ty.is_dir() {
                if !expected
                    .keys()
                    .any(|file| file.starts_with(&format!("{key}/")))
                {
                    return Ok(Custom);
                }
                pending.push(path);
                continue;
            }
            if !ty.is_file() || disk.len() >= 128 {
                return Ok(Custom);
            }
            let Some(left) = remaining.checked_sub(item.metadata()?.len()) else {
                return Ok(Custom);
            };
            remaining = left;
            disk.insert(key, fs::read(path)?);
        }
    }
    let stamp = disk.remove(STAMP);
    let hash = fingerprint(&disk);
    if let Some(stamp) = stamp {
        if stamp != hash.as_bytes() {
            return Ok(Custom);
        }
        if disk != expected {
            return Ok(Older);
        }
    }
    if disk == expected {
        Ok(Current)
    } else if LEGACY.contains(&(name, &hash)) {
        Ok(Older)
    } else {
        Ok(Custom)
    }
}
