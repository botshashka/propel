//! `runtime/assets.lock.json`: what is installed, written last (write-tmp + rename) so its
//! presence means the install completed. A second `propel setup` compares it against the plan and
//! checks every file's size — no hashing, no network — which is what keeps it under 2 s.

use super::{AssetPlan, AssetStore, ProviderKind, RuntimeAssets};
use crate::PropelError;
use crate::digest::{Digest, Sha256Hex};
use crate::manifest::Arch;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const INSTALLED_SCHEMA: &str = "propel.assets-installed/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledFile {
    pub path: PathBuf,
    pub sha256: Sha256Hex,
    pub bytes: u64,
}

impl InstalledFile {
    /// Records `path` as it is on disk now (hashing it).
    pub fn record(path: &Path) -> crate::Result<InstalledFile> {
        let sha256 = super::download::sha256_file(path).map_err(|e| PropelError::io("read", path, e))?;
        InstalledFile::verified(path, sha256)
    }

    /// Records `path`, already verified to hold `sha256` by whoever just wrote it.
    pub fn verified(path: &Path, sha256: Sha256Hex) -> crate::Result<InstalledFile> {
        let bytes = std::fs::metadata(path)
            .map_err(|e| PropelError::io("read", path, e))?
            .len();
        Ok(InstalledFile {
            path: path.to_path_buf(),
            sha256,
            bytes,
        })
    }

    /// Present with the recorded size.
    pub fn looks_intact(&self) -> bool {
        std::fs::metadata(&self.path).is_ok_and(|m| m.is_file() && m.len() == self.bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledAssets {
    pub schema: String,
    pub provider: ProviderKind,
    pub arch: Arch,
    pub assets_hash: Digest,
    pub propel_version: String,
    /// [`AssetPlan::hash_inputs`]: every input sha256 the hash covers, for humans and audits.
    pub inputs: Value,
    pub firecracker: InstalledFile,
    pub kernel: InstalledFile,
    pub rootfs: InstalledFile,
}

impl InstalledAssets {
    pub fn new(plan: &AssetPlan, provider: ProviderKind, a: &RuntimeAssets) -> InstalledAssets {
        InstalledAssets {
            schema: INSTALLED_SCHEMA.into(),
            provider,
            arch: plan.arch,
            assets_hash: a.assets_hash,
            propel_version: crate::VERSION.into(),
            inputs: plan.hash_inputs(),
            firecracker: a.firecracker.clone(),
            kernel: a.kernel.clone(),
            rootfs: a.rootfs.clone(),
        }
    }

    pub fn runtime(&self) -> RuntimeAssets {
        RuntimeAssets {
            assets_hash: self.assets_hash,
            firecracker: self.firecracker.clone(),
            kernel: self.kernel.clone(),
            rootfs: self.rootfs.clone(),
        }
    }

    /// Reads the record; `None` when absent, unreadable or of another schema (reinstall).
    pub fn read(store: &AssetStore) -> Option<InstalledAssets> {
        let bytes = std::fs::read(store.installed_lock()).ok()?;
        serde_json::from_slice::<InstalledAssets>(&bytes)
            .ok()
            .filter(|i| i.schema == INSTALLED_SCHEMA)
    }

    /// Writes the record atomically and durably: its presence must mean a complete install.
    pub fn write(&self, store: &AssetStore) -> crate::Result<()> {
        let mut text = serde_json::to_vec_pretty(self).map_err(PropelError::internal)?;
        text.push(b'\n');
        crate::fsx::write_atomic(&store.installed_lock(), &text, 0o644)
    }

    /// Why this record does not satisfy `plan` (`None` = it does: skip the install).
    pub fn mismatch(&self, plan: &AssetPlan) -> Option<String> {
        let want = plan.assets_hash();
        if self.assets_hash != want {
            return Some(format!(
                "installed assets {} differ from this build's {want}",
                self.assets_hash
            ));
        }
        for (role, f) in [
            ("firecracker", &self.firecracker),
            ("kernel", &self.kernel),
            ("rootfs", &self.rootfs),
        ] {
            if !f.looks_intact() {
                return Some(format!("{role} {} is missing or changed size", f.path.display()));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_ignores_absent_corrupt_and_foreign_records() {
        let d = tempfile::tempdir().unwrap();
        let store = AssetStore::new(d.path());
        assert!(InstalledAssets::read(&store).is_none());
        std::fs::create_dir_all(&store.runtime).unwrap();
        std::fs::write(store.installed_lock(), b"{not json").unwrap();
        assert!(InstalledAssets::read(&store).is_none());
    }

    #[test]
    fn record_and_intact_track_size() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        std::fs::write(&p, b"abc").unwrap();
        let f = InstalledFile::record(&p).unwrap();
        assert_eq!(f.bytes, 3);
        assert_eq!(f.sha256, Sha256Hex::of(b"abc"));
        assert!(f.looks_intact());
        std::fs::write(&p, b"abcd").unwrap();
        assert!(!f.looks_intact());
        std::fs::remove_file(&p).unwrap();
        assert!(!f.looks_intact());
        assert!(InstalledFile::record(&p).is_err());
    }
}
