//! Runtime assets (spec §2.4): the pinned upstream inputs in `assets/assets.lock.toml`, the
//! `assets_hash` that names their combination, and the [`AssetProvider`]s that install them under
//! `$PROPEL_HOME/runtime/`.
//!
//! - [`AssetLock`]: the embedded (or `--assets-lock`) lock, strict schema.
//! - [`AssetPlan`]: the lock resolved for one arch plus the embedded guest payload; its
//!   [`assets_hash`](AssetPlan::assets_hash) hashes inputs, not output bytes (ext4 output isn't
//!   byte-reproducible), and never URLs or the provider — mirrors and Option 1 keep it unchanged.
//! - [`AssetStore`]: the `runtime/` layout. [`installed`]: the `assets.lock.json` record.
//! - [`LocalBuildProvider`] (v0.1) and [`GitHubReleaseProvider`] (Option 1, stub).

use crate::PropelError;
use crate::digest::{Digest, Sha256Hex};
use crate::manifest::Arch;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub mod download;
pub mod github;
pub mod installed;
pub mod local;
pub mod oci;
pub mod rootfs;

pub use github::GitHubReleaseProvider;
pub use local::LocalBuildProvider;

/// The lock compiled into this build.
pub const EMBEDDED_LOCK: &str = include_str!("../../../assets/assets.lock.toml");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerArch<T> {
    pub version: String,
    pub x86_64: T,
    pub aarch64: T,
}

impl<T> PerArch<T> {
    pub fn get(&self, arch: Arch) -> &T {
        match arch {
            Arch::X86_64 => &self.x86_64,
            Arch::Aarch64 => &self.aarch64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirecrackerAsset {
    pub url: String,
    pub sha256: Sha256Hex,
    /// Path of the binary inside the tarball.
    pub member: String,
    pub binary_sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileAsset {
    pub url: String,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JdkAsset {
    pub url: String,
    pub sha256: Sha256Hex,
    /// The tarball's top-level directory, replaced by `/opt/jdk`.
    pub strip: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrySource {
    /// `https://HOST` — the API root is `{registry}/v2/`.
    pub registry: String,
    pub repository: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layer {
    pub digest: Digest,
    pub size: u64,
    pub media_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseArch {
    pub manifest_digest: Digest,
    pub layers: Vec<Layer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseImage {
    pub image: String,
    pub index_digest: Digest,
    pub sources: Vec<RegistrySource>,
    pub x86_64: BaseArch,
    pub aarch64: BaseArch,
}

/// `assets/assets.lock.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetLock {
    pub schema: u32,
    pub provider: String,
    pub rootfs_build: u32,
    pub firecracker: PerArch<FirecrackerAsset>,
    pub kernel: PerArch<FileAsset>,
    pub jdk: PerArch<JdkAsset>,
    pub base: BaseImage,
}

pub const LOCK_SCHEMA: u32 = 1;
const GZIP_LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const DOCKER_GZIP_LAYER: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";

impl AssetLock {
    pub fn embedded() -> AssetLock {
        AssetLock::parse(EMBEDDED_LOCK, "embedded assets.lock.toml").expect("the embedded lock is valid")
    }

    /// Parses and validates a lock; `origin` names it in errors.
    pub fn parse(text: &str, origin: &str) -> crate::Result<AssetLock> {
        let invalid = |m: String| PropelError::InvalidArgument(format!("{origin}: {m}"));
        let lock: AssetLock = toml::from_str(text).map_err(|e| invalid(e.message().to_owned()))?;
        if lock.schema != LOCK_SCHEMA {
            return Err(invalid(format!(
                "schema must be {LOCK_SCHEMA}, not {}",
                lock.schema
            )));
        }
        if !matches!(lock.provider.as_str(), "local-build" | "github-release") {
            return Err(invalid(format!(
                "provider must be \"local-build\" or \"github-release\", not {:?}",
                lock.provider
            )));
        }
        if lock.base.sources.is_empty() {
            return Err(invalid("base.sources must list at least one registry".into()));
        }
        for s in &lock.base.sources {
            if !s.registry.starts_with("https://") || s.registry.ends_with('/') {
                return Err(invalid(format!(
                    "base.sources registry {:?} must be https://HOST with no trailing slash",
                    s.registry
                )));
            }
        }
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let b = lock.base.for_arch(arch);
            if b.layers.is_empty() {
                return Err(invalid(format!("base.{} has no layers", arch_str(arch))));
            }
            if let Some(l) = b
                .layers
                .iter()
                .find(|l| l.media_type != GZIP_LAYER && l.media_type != DOCKER_GZIP_LAYER)
            {
                return Err(invalid(format!(
                    "base.{} layer {} has media type {:?}; only gzip tar layers are supported",
                    arch_str(arch),
                    l.digest,
                    l.media_type
                )));
            }
            let urls = [
                &lock.firecracker.get(arch).url,
                &lock.kernel.get(arch).url,
                &lock.jdk.get(arch).url,
            ];
            if let Some(u) = urls.into_iter().find(|u| !u.starts_with("https://")) {
                return Err(invalid(format!("{u:?} is not an https:// URL")));
            }
        }
        Ok(lock)
    }

    /// Reads `--assets-lock PATH`.
    pub fn from_file(path: &Path) -> crate::Result<AssetLock> {
        let text = std::fs::read_to_string(path).map_err(|e| PropelError::NotFound {
            kind: "assets lock".into(),
            id: format!("{} ({e})", path.display()),
        })?;
        AssetLock::parse(&text, &path.display().to_string())
    }
}

impl BaseImage {
    pub fn for_arch(&self, arch: Arch) -> &BaseArch {
        match arch {
            Arch::X86_64 => &self.x86_64,
            Arch::Aarch64 => &self.aarch64,
        }
    }
}

pub fn arch_str(a: Arch) -> &'static str {
    match a {
        Arch::X86_64 => "x86_64",
        Arch::Aarch64 => "aarch64",
    }
}

/// The guest-side files Propel itself puts into every rootfs (spec §2.4 step 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestPayload {
    pub guest_init: Vec<u8>,
    pub agent_jar: Vec<u8>,
}

impl GuestPayload {
    /// This build's payload; `env_unsupported` for a dev build that embeds the stub guest init.
    pub fn embedded() -> crate::Result<GuestPayload> {
        Ok(GuestPayload {
            guest_init: crate::embedded::guest_init()?.to_vec(),
            agent_jar: crate::embedded::AGENT_JAR.to_vec(),
        })
    }
}

/// A lock resolved for one arch, plus the guest payload: everything `assets_hash` covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPlan {
    pub arch: Arch,
    pub provider: String,
    pub rootfs_build: u32,
    pub firecracker_version: String,
    pub firecracker: FirecrackerAsset,
    pub kernel_version: String,
    pub kernel: FileAsset,
    pub jdk_version: String,
    pub jdk: JdkAsset,
    pub base_image: String,
    pub base_index: Digest,
    pub base: BaseArch,
    pub sources: Vec<RegistrySource>,
    pub payload: GuestPayload,
}

impl AssetPlan {
    pub fn new(lock: &AssetLock, arch: Arch, payload: GuestPayload) -> AssetPlan {
        AssetPlan {
            arch,
            provider: lock.provider.clone(),
            rootfs_build: lock.rootfs_build,
            firecracker_version: lock.firecracker.version.clone(),
            firecracker: lock.firecracker.get(arch).clone(),
            kernel_version: lock.kernel.version.clone(),
            kernel: lock.kernel.get(arch).clone(),
            jdk_version: lock.jdk.version.clone(),
            jdk: lock.jdk.get(arch).clone(),
            base_image: lock.base.image.clone(),
            base_index: lock.base.index_digest,
            base: lock.base.for_arch(arch).clone(),
            sources: lock.base.sources.clone(),
            payload,
        }
    }

    /// The canonical object `assets_hash` is the JCS digest of. Inputs only: every upstream
    /// sha256, the guest payload digests, the rootfs build version — no URLs, no provider.
    pub fn hash_inputs(&self) -> Value {
        let files: serde_json::Map<String, Value> = rootfs::ROOTFS_FILES
            .iter()
            .map(|f| (f.path.to_owned(), json!(Sha256Hex::of(f.bytes))))
            .collect();
        json!({
            "schema": "propel.assets/v1",
            "arch": arch_str(self.arch),
            "rootfs_build": self.rootfs_build,
            "firecracker": {
                "version": self.firecracker_version,
                "sha256": self.firecracker.sha256,
                "binary_sha256": self.firecracker.binary_sha256,
            },
            "kernel": { "version": self.kernel_version, "sha256": self.kernel.sha256 },
            "jdk": { "version": self.jdk_version, "sha256": self.jdk.sha256, "strip": self.jdk.strip },
            "base": {
                "image": self.base_image,
                "index_digest": self.base_index,
                "manifest_digest": self.base.manifest_digest,
                "layers": self.base.layers.iter().map(|l| l.digest).collect::<Vec<_>>(),
            },
            "guest": {
                "guest_init": Sha256Hex::of(&self.payload.guest_init),
                "guard_agent": Sha256Hex::of(&self.payload.agent_jar),
                "files": files,
            },
        })
    }

    pub fn assets_hash(&self) -> Digest {
        crate::jcs::digest(&self.hash_inputs()).expect("asset inputs hold no large integers")
    }

    /// One-line human summary of what gets installed.
    pub fn summary(&self) -> String {
        format!(
            "Firecracker {}, kernel {}, Temurin {}, {}",
            self.firecracker_version, self.kernel_version, self.jdk_version, self.base_image
        )
    }
}

/// `$PROPEL_HOME/runtime/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetStore {
    pub runtime: PathBuf,
}

impl AssetStore {
    pub fn new(propel_home: &Path) -> AssetStore {
        AssetStore {
            runtime: propel_home.join("runtime"),
        }
    }

    pub fn dl_dir(&self) -> PathBuf {
        self.runtime.join("dl")
    }

    /// Download cache entry, by content.
    pub fn dl(&self, sha256: &Sha256Hex) -> PathBuf {
        self.dl_dir().join(sha256.to_string())
    }

    pub fn firecracker(&self, version: &str, arch: Arch) -> PathBuf {
        self.runtime
            .join("firecracker")
            .join(format!("v{version}-{}", arch_str(arch)))
            .join("firecracker")
    }

    pub fn kernel(&self, version: &str, arch: Arch) -> PathBuf {
        self.runtime
            .join("kernel")
            .join(format!("vmlinux-{version}-{}", arch_str(arch)))
    }

    /// `rootfs/sha256-<hex>.ext4` (the `images/` naming: no `:` in file names).
    pub fn rootfs(&self, assets_hash: &Digest) -> PathBuf {
        self.runtime
            .join("rootfs")
            .join(format!("sha256-{}.ext4", hex::encode(assets_hash.0)))
    }

    pub fn build_dir(&self) -> PathBuf {
        self.runtime.join(".build")
    }

    pub fn installed_lock(&self) -> PathBuf {
        self.runtime.join("assets.lock.json")
    }
}

/// What a provider installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAssets {
    pub assets_hash: Digest,
    pub firecracker: installed::InstalledFile,
    pub kernel: installed::InstalledFile,
    pub rootfs: installed::InstalledFile,
}

/// Download accounting, for "the second `setup` downloads nothing".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadStats {
    pub downloads: u64,
    pub bytes: u64,
    /// Inputs found already verified in `runtime/dl/`.
    pub cached: u64,
}

/// Progress reporting for long installs. Every method has a no-op default.
pub trait Progress {
    /// A new phase, e.g. "Downloading Temurin 25.0.5.1+2".
    fn step(&self, _msg: &str) {}
}

/// Reports nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProgress;
impl Progress for NoProgress {}

/// Installs a plan's runtime assets into a store (spec §2.4).
///
/// Synchronous: `propel setup` is a one-shot command, and the M4 daemon calls providers from a
/// blocking task.
pub trait AssetProvider: Send + Sync + std::fmt::Debug {
    /// `"local-build"` (v0.1) or `"github-release"` (Option 1).
    fn id(&self) -> &'static str;
    fn ensure(
        &self,
        plan: &AssetPlan,
        store: &AssetStore,
        p: &dyn Progress,
    ) -> crate::Result<(RuntimeAssets, DownloadStats)>;
}

/// The provider a lock names.
pub fn provider_for(
    lock_provider: &str,
    transport: std::sync::Arc<dyn download::Transport>,
) -> crate::Result<Box<dyn AssetProvider>> {
    match lock_provider {
        "local-build" => Ok(Box::new(LocalBuildProvider::new(transport))),
        "github-release" => Ok(Box::new(GitHubReleaseProvider)),
        other => Err(PropelError::InvalidArgument(format!(
            "unknown asset provider {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests;
