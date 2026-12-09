//! The snapshot manifest, `propel.snapshot/v1` (spec §2.2).
//!
//! Forward compatibility: readers ignore unknown fields *semantically* but preserve them (`extra`)
//! so a re-commit never drops a newer writer's data and `fingerprint_hash` stays verifiable.
//! Enum-valued fields that v0.2 extends (`lifecycle`, `disk_mode`, `boot_memory`, `state`) are
//! open enums: unknown values parse, round-trip, and make the snapshot ineligible
//! (`unsupported_snapshot`) rather than unreadable.

use crate::digest::{Digest, Sha256Hex};
use crate::open_enum;
use crate::{PropelError, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const SNAPSHOT_SCHEMA: &str = "propel.snapshot/v1";

open_enum!(
    /// `ready` is the only restorable state; staging never has a manifest.
    pub SnapshotState { Ready => "ready", Invalid => "invalid" }
);
open_enum!(
    /// v0.2 adds `durable`.
    pub Lifecycle { Ephemeral => "ephemeral", Durable => "durable" }
);
open_enum!(
    /// v0.1 supports only `ephemeral-overlay`; `durable-volume` is the v0.2 value.
    pub DiskMode { EphemeralOverlay => "ephemeral-overlay", DurableVolume => "durable-volume" }
);
open_enum!(
    /// v0.1 always boots `anon-4k`, restorable by hugetlb-File and Uffd-4k alike (§4.2).
    pub BootMemory { Anon4k => "anon-4k" }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    pub fn host() -> Option<Self> {
        match std::env::consts::ARCH {
            "x86_64" => Some(Arch::X86_64),
            "aarch64" => Some(Arch::Aarch64),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vmm {
    pub name: String,
    pub version: String,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostKernel {
    pub release: String,
    pub version: String,
}

/// v0.2: the durable volume generation this snapshot captured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskGeneration {
    pub volume_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub vmm: Vmm,
    pub host_kernel: HostKernel,
    pub cpu_fingerprint: Digest,
    pub arch: Arch,
    pub recipe_hash: Digest,
    pub assets_hash: Digest,
    pub memory_mib: u32,
    pub vcpus: u32,
    pub boot_memory: BootMemory,
    pub disk_mode: DiskMode,
    /// Always serialised (as `null` in v0.1) so the hash input shape is fixed.
    pub disk_generation: Option<DiskGeneration>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Fingerprint {
    /// `sha256(JCS(fingerprint))`.
    pub fn hash(&self) -> Digest {
        crate::jcs::digest(self).expect("fingerprints contain only JCS-safe values")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDigest {
    pub sha256: Sha256Hex,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageRole {
    Rootfs,
    Server,
}

/// A drive image the vmstate references by absolute path (§2.1 absolute-path invariant).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    pub role: ImageRole,
    pub path: String,
    pub sha256: Sha256Hex,
    /// Checked against the file size on every spawn (full sha256 only on `warm`/`prune --verify`).
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotKind {
    Hugetlbfs,
    Tmpfs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotTier {
    pub kind: HotKind,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskTierState {
    Pending,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskTier {
    pub state: DiskTierState,
    pub format: String,
    pub page_bytes: u64,
    pub compression: String,
    pub bytes: u64,
    pub index_sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tiers {
    pub hot: Option<HotTier>,
    pub disk: Option<DiskTier>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemArtifact {
    pub bytes: u64,
    pub nonzero_bytes: u64,
    pub tiers: Tiers,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifacts {
    pub vmstate: FileDigest,
    pub images: Vec<ImageRef>,
    pub mem: MemArtifact,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestPort {
    pub guest: u16,
    pub proto: propel_proto::api::PortProto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<propel_proto::api::PortRole>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    #[serde(rename = "type")]
    pub kind: crate::recipe::ServerType,
    pub version: String,
    pub build: u32,
    pub protocol: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestInfo {
    pub ports: Vec<GuestPort>,
    pub server: ServerInfo,
    pub java_args: Vec<String>,
    pub egress: crate::recipe::Egress,
    pub debug_exec: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: String,
    pub id: String,
    pub name: Option<String>,
    pub state: SnapshotState,
    pub created_at: Timestamp,
    pub max_age_s: u64,
    pub expires_at: Timestamp,
    pub lifecycle: Lifecycle,
    pub fingerprint: Fingerprint,
    pub fingerprint_hash: Digest,
    pub artifacts: Artifacts,
    pub guest: GuestInfo,
    /// Informational timings (`bake_ms`, `boot_to_ready_ms`, …).
    #[serde(default)]
    pub stats: BTreeMap<String, u64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Manifest {
    /// Parses `manifest.json`: the schema id must match exactly and `fingerprint_hash` must equal
    /// the recomputed hash (a mismatch means corruption or tampering).
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let v: Value = serde_json::from_slice(bytes)
            .map_err(|e| PropelError::internal(format!("manifest is not JSON: {e}")))?;
        match v.get("schema").and_then(Value::as_str) {
            Some(SNAPSHOT_SCHEMA) => {}
            other => {
                return Err(PropelError::UnsupportedSnapshot {
                    id: v.get("id").and_then(Value::as_str).unwrap_or("?").to_owned(),
                    reasons: vec![propel_proto::api::IneligibleReason {
                        field: "schema".into(),
                        kind: propel_proto::api::IneligibleKind::Unsupported,
                        snapshot: other.map(|s| Value::String(s.to_owned())),
                        host: Some(Value::String(SNAPSHOT_SCHEMA.into())),
                    }],
                });
            }
        }
        let m: Manifest = serde_json::from_value(v)
            .map_err(|e| PropelError::internal(format!("manifest is malformed: {e}")))?;
        let actual = m.fingerprint.hash();
        if actual != m.fingerprint_hash {
            return Err(PropelError::internal(format!(
                "manifest {}: fingerprint_hash {} does not match fingerprint ({actual})",
                m.id, m.fingerprint_hash
            )));
        }
        Ok(m)
    }

    /// Pretty JSON as committed to disk (written last via tmp + fsync + rename).
    pub fn to_json_pretty(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec_pretty(self).expect("manifests always serialise");
        out.push(b'\n');
        out
    }

    /// Re-derives `fingerprint_hash` after the fingerprint was built or changed.
    pub fn seal(&mut self) {
        self.fingerprint_hash = self.fingerprint.hash();
    }

    /// The API view (`GET /v1/snapshots/{id}`).
    pub fn to_api(
        &self,
        eligibility: &crate::eligibility::Eligibility,
    ) -> propel_proto::api::Snapshot<Manifest> {
        propel_proto::api::Snapshot {
            manifest: self.clone(),
            eligible: eligibility.is_eligible(),
            ineligible_reasons: eligibility.reasons.clone(),
            cached: false,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
