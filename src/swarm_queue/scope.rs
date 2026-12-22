//! Bounded single-file workspace fingerprints. Keep contents out of the ledger.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path};

const MAX_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Baseline {
    others: String,
    pub(super) target: String,
}

fn frame(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}

fn hash_entry(
    digest: &mut Sha256,
    rel: &Path,
    path: &Path,
    meta: &fs::Metadata,
    limit: u64,
) -> Result<u64> {
    frame(digest, rel.as_os_str().as_encoded_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        digest.update(meta.permissions().mode().to_le_bytes());
    }
    if meta.is_symlink() {
        digest.update(b"link");
        frame(digest, fs::read_link(path)?.as_os_str().as_encoded_bytes());
    } else if meta.is_dir() {
        digest.update(b"dir");
    } else {
        ensure!(
            meta.is_file() && meta.len() <= limit,
            "unsupported workspace entry"
        );
        digest.update(b"file");
        digest.update(meta.len().to_le_bytes());
        let bytes = std::io::copy(&mut fs::File::open(path)?.take(meta.len() + 1), digest)?;
        ensure!(bytes == meta.len(), "file changed during capture");
        return Ok(bytes);
    }
    Ok(0)
}

impl Baseline {
    pub(super) fn same_scope(&self, new: &Self) -> bool {
        self.others == new.others
    }

    // Integration can add unrelated files. Recheck only the reviewed output.
    pub(super) fn current_target(root: &Path, target: &Path) -> Result<String> {
        let path = root.join(target);
        let meta = fs::symlink_metadata(&path)?;
        ensure!(meta.is_file() && path.canonicalize()? == path, "target moved");
        let mut digest = Sha256::new();
        let rel = target.components().collect::<std::path::PathBuf>();
        hash_entry(&mut digest, &rel, &path, &meta, MAX_BYTES)?;
        Ok(hex::encode(digest.finalize()))
    }

    pub(super) fn capture(root: &Path, target: &Path) -> Result<Self> {
        ensure!(root.canonicalize()? == root, "workspace moved");
        let ledger = crate::proc::home_dir().join(".cuttle/swarm");
        let ledger = ledger.canonicalize().unwrap_or(ledger);
        let mut other = Sha256::new();
        let mut owned = Sha256::new();
        let mut count = 0;
        let mut remaining = MAX_BYTES;
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let mut paths = Vec::new();
            for entry in fs::read_dir(&dir)? {
                count += 1;
                ensure!(count <= 20000, "workspace has too many entries");
                paths.push(entry?.path());
            }
            paths.sort_unstable();
            for p in paths {
                let rel = p.strip_prefix(root)?;
                if p == ledger || rel == Path::new(".git") {
                    continue;
                }
                let is_owned = rel == target;
                let meta = fs::symlink_metadata(&p)?;
                ensure!(!is_owned || meta.is_file(), "expected regular file");
                let digest = if is_owned { &mut owned } else { &mut other };
                remaining -= hash_entry(digest, rel, &p, &meta, remaining)?;
                if meta.is_dir() {
                    pending.push(p);
                }
            }
        }
        Ok(Self {
            others: hex::encode(other.finalize()),
            target: hex::encode(owned.finalize()),
        })
    }
}
