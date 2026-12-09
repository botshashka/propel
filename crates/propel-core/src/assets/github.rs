//! [`GitHubReleaseProvider`] — Option 1 (spec §2.4), documented and stubbed, not built.
//!
//! **What it will do.** Same lock, same `assets_hash`. Firecracker and the kernel install exactly
//! as with [`LocalBuildProvider`](super::LocalBuildProvider); the rootfs, instead of being built
//! here, is downloaded prebuilt from this repo's GitHub Releases as
//! [`rootfs_asset_name`] (`rootfs-sha256-<hex>-<arch>.ext4.zst`), sha256-verified against the
//! release's `SHA256SUMS`, and `zstd -d`'d into `runtime/rootfs/` (~5–10 s instead of a full
//! build).
//!
//! **How to switch.** Set `provider = "github-release"` in `assets/assets.lock.toml` and add a
//! release workflow that runs `propel setup` (the local build) in CI for each arch and uploads the
//! image. Nothing else changes: `assets_hash` hashes inputs, never the provider, so both providers
//! name the same image identically by construction.

use super::{AssetPlan, AssetProvider, AssetStore, DownloadStats, Progress, RuntimeAssets, arch_str};
use crate::PropelError;
use crate::digest::Digest;
use crate::manifest::Arch;

/// The repository whose releases carry prebuilt rootfs images.
pub const RELEASE_REPO: &str = "botshashka/propel";

#[derive(Debug, Default)]
pub struct GitHubReleaseProvider;

/// The release asset name of a prebuilt rootfs.
pub fn rootfs_asset_name(assets_hash: &Digest, arch: Arch) -> String {
    format!(
        "rootfs-sha256-{}-{}.ext4.zst",
        hex::encode(assets_hash.0),
        arch_str(arch)
    )
}

/// Where Option 1 will download it from (one release per `assets_hash`).
pub fn rootfs_url(assets_hash: &Digest, arch: Arch) -> String {
    let short = &hex::encode(assets_hash.0)[..12];
    format!(
        "https://github.com/{RELEASE_REPO}/releases/download/assets-{short}/{}",
        rootfs_asset_name(assets_hash, arch)
    )
}

impl AssetProvider for GitHubReleaseProvider {
    fn id(&self) -> &'static str {
        "github-release"
    }

    fn ensure(
        &self,
        plan: &AssetPlan,
        _store: &AssetStore,
        _p: &dyn Progress,
    ) -> crate::Result<(RuntimeAssets, DownloadStats)> {
        Err(PropelError::NotImplemented {
            feature: format!(
                "the github-release asset provider (prebuilt {})",
                rootfs_asset_name(&plan.assets_hash(), plan.arch)
            ),
            available_in: Some("Option 1, after v0.1; use provider = \"local-build\"".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::{AssetLock, GuestPayload, NoProgress};

    #[test]
    fn stub_names_the_prebuilt_image_and_refuses() {
        let plan = AssetPlan::new(
            &AssetLock::embedded(),
            Arch::X86_64,
            GuestPayload {
                guest_init: b"init".to_vec(),
                agent_jar: b"jar".to_vec(),
            },
        );
        let p = GitHubReleaseProvider;
        assert_eq!(p.id(), "github-release");
        let d = tempfile::tempdir().unwrap();
        let e = p
            .ensure(&plan, &AssetStore::new(d.path()), &NoProgress)
            .unwrap_err();
        assert_eq!(e.exit_code(), 8);
        let name = rootfs_asset_name(&plan.assets_hash(), Arch::X86_64);
        assert!(e.to_string().contains(&name), "{e}");
        assert!(name.starts_with("rootfs-sha256-") && name.ends_with("-x86_64.ext4.zst"));
        let url = rootfs_url(&plan.assets_hash(), Arch::Aarch64);
        assert!(url.starts_with("https://github.com/botshashka/propel/releases/download/assets-"));
        assert!(url.ends_with("-aarch64.ext4.zst"));
    }
}
