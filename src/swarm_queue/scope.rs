//! Bounded single-file workspace fingerprints. Keep contents out of the ledger.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path};

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Baseline {
    others: String,
    pub(super) target: String,
}

fn frame(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}

impl Baseline {
    pub(super) fn same_scope(&self, new: &Self) -> bool {
        self.others == new.others
    }

    pub(super) fn capture(root: &Path, target: &Path) -> Result<Self> {
        ensure!(root.canonicalize()? == root, "workspace moved");
        let ledger = crate::proc::home_dir().join(".cuttle/swarm");
        let ledger = ledger.canonicalize().unwrap_or(ledger);
        let mut other = Sha256::new();
        let mut owned = Sha256::new();
        let mut count = 0;
        let mut remaining = 128 * 1024 * 1024u64;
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
                frame(digest, rel.as_os_str().as_encoded_bytes());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    digest.update(meta.permissions().mode().to_le_bytes());
                }
                if meta.is_symlink() {
                    digest.update(b"link");
                    frame(digest, fs::read_link(&p)?.as_os_str().as_encoded_bytes());
                } else if meta.is_dir() {
                    digest.update(b"dir");
                    pending.push(p);
                } else {
                    ensure!(
                        meta.is_file() && meta.len() <= remaining,
                        "unsupported workspace entry"
                    );
                    digest.update(b"file");
                    digest.update(meta.len().to_le_bytes());
                    let bytes =
                        std::io::copy(&mut fs::File::open(p)?.take(meta.len() + 1), digest)?;
                    ensure!(bytes == meta.len(), "file changed during capture");
                    remaining -= bytes;
                }
            }
        }
        Ok(Self {
            others: hex::encode(other.finalize()),
            target: hex::encode(owned.finalize()),
        })
    }
}
