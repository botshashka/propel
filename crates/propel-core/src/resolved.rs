//! The resolved recipe and its `recipe_hash` (spec §5.3).
//!
//! Resolution (Fill v3, Modrinth, blob uploads) produces a [`Resolution`]: the concrete
//! build number and the sha256 of every input. [`ResolvedRecipe::new`] combines it with the
//! [`Recipe`] into a fully explicit, default-applied description of the server, and
//! `recipe_hash = sha256(JCS(resolved recipe))`.
//!
//! What is *not* hashed: the recipe `name` (a label — renaming must not invalidate a snapshot),
//! TOML formatting/key order, the declaration order of plugins/files (artifacts are sorted by
//! destination, which also makes duplicate destinations an error), and how a destination is
//! spelled (`./a` and `a` are the same file).

use crate::assets::rootfs;
use crate::digest::{Digest, Sha256Hex};
use crate::recipe::{
    Build, Egress, PropertyValue, ReadyCondition, Recipe, ServerType, Vm, level_name, normalize_dest,
};
use crate::{PropelError, Result};
use propel_proto::guest::{LaunchConfig, LaunchEgress, LaunchNetwork, LaunchVm};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

pub const RESOLVED_SCHEMA: u32 = 1;

/// `server.properties` Propel sets unless the recipe overrides them (Paper 26.3 ships
/// `white-list=true`).
pub fn default_properties() -> BTreeMap<String, PropertyValue> {
    [
        ("online-mode", false),
        ("white-list", false),
        ("enable-rcon", false),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), PropertyValue::Bool(v)))
    .collect()
}

/// Bukkit's config file in the server dir.
pub const BUKKIT_YML: &str = "bukkit.yml";

/// The `bukkit.yml` Propel writes unless the recipe brings its own (`[[files]]` with
/// `dest = "bukkit.yml"`): every player reaches the guest from the one forwarder address, so
/// Bukkit's per-IP `connection-throttle` (4 s by default) would kick a second player who joins —
/// or a zero-kick `reset`'s reconnects — with "Connection throttled". Paper fills in every key
/// this leaves out and writes the whole file back on its first start (the bake).
pub const DEFAULT_BUKKIT_YML: &str = "# Written by Propel: every connection arrives from its forwarder's one address,\n\
# so the per-IP connection throttle is off. Bring your own bukkit.yml through [[files]] to\n\
# change it.\n\
settings:\n  connection-throttle: -1\n";

/// Every file Propel writes with a default the recipe may replace: server-dir path → content.
pub const DEFAULT_FILES: &[(&str, &str)] = &[(BUKKIT_YML, DEFAULT_BUKKIT_YML)];

/// The [`DEFAULT_FILES`] no artifact replaces.
fn default_files_for(artifacts: &[Artifact]) -> BTreeMap<&'static str, &'static str> {
    DEFAULT_FILES
        .iter()
        .filter(|(d, _)| !artifacts.iter().any(|a| a.dest == *d))
        .copied()
        .collect()
}

/// Concrete inputs found by resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub server_build: u32,
    pub server_sha256: Sha256Hex,
    /// Every plugin jar (a `path` directory contributes one entry per jar).
    pub plugins: Vec<ResolvedFile>,
    /// One digest per recipe `[[files]]` entry, keyed by its (normalized) `dest`.
    pub files: Vec<ResolvedFile>,
    /// Digest of the deterministic world tar, when the recipe has `[world]`.
    pub world: Option<Sha256Hex>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFile {
    /// Path inside the server dir, e.g. `plugins/LuckPerms-Bukkit-5.5.71.jar`.
    pub dest: String,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactRole {
    ServerJar,
    Plugin,
    File,
    World,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub role: ArtifactRole,
    pub dest: String,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedServer {
    #[serde(rename = "type")]
    pub kind: ServerType,
    pub version: String,
    pub build: u32,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedJava {
    pub heap_mib: u32,
    /// The complete JVM argument list (Propel's fixed flags, then the recipe's `java.args`).
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedNetwork {
    pub ports: Vec<u16>,
    pub egress: Egress,
    /// Empty unless `egress = "nat"` (DNS is ignored offline, so it must not affect the hash).
    pub dns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedWarmup {
    pub line: String,
    pub expect: Option<String>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedSnapshot {
    pub ready: ReadyCondition,
    pub warmup: Vec<ResolvedWarmup>,
    pub settle_ms: u64,
    pub prep: bool,
    pub max_age_s: u64,
    pub debug_exec: bool,
    /// [`Recipe::warmup_join`] (default applied). Absent when off, so a recipe without the join
    /// hashes as it did before the field existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warmup_join: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedRecipe {
    pub recipe_schema: u32,
    pub server: ResolvedServer,
    /// Sorted by `dest`.
    pub artifacts: Vec<Artifact>,
    pub properties: BTreeMap<String, PropertyValue>,
    /// The sha256 of each [`ResolvedRecipe::default_files`] entry the image gets. Snapshots are
    /// found by `recipe_hash`, so a Propel whose defaults differ never reuses one baked with
    /// another's. Absent when there are none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub defaults: BTreeMap<String, Sha256Hex>,
    pub vm: Vm,
    pub java: ResolvedJava,
    pub network: ResolvedNetwork,
    pub snapshot: ResolvedSnapshot,
}

/// Propel's fixed JVM flags followed by the recipe's (spec §4.2).
pub fn jvm_args(heap_mib: u32, extra: &[String]) -> Vec<String> {
    let heap = crate::recipe::MemSize { mib: heap_mib };
    let mut args = vec![
        format!("-Xms{heap}"),
        format!("-Xmx{heap}"),
        "-XX:+UseG1GC".to_owned(),
        format!("-javaagent:/{}", rootfs::AGENT_PATH),
        "-Dsun.net.inetaddr.ttl=0".to_owned(),
        format!("-Djava.security.properties=/{}", rootfs::JAVA_SECURITY_PATH),
    ];
    args.extend(extra.iter().cloned());
    args
}

/// The first way two artifacts' destinations overlap — one inside the other (a file `plugins`
/// next to `plugins/x.jar`, a `[[files]]` entry inside the world) — or one lands on a path
/// Propel writes itself. Each input owns its whole destination, so nothing writes through
/// another's.
pub fn dest_conflict(artifacts: &[Artifact]) -> Option<String> {
    let by_dest: BTreeMap<&str, ArtifactRole> = artifacts.iter().map(|a| (a.dest.as_str(), a.role)).collect();
    for a in artifacts {
        if crate::recipe::written_by_propel(&a.dest) {
            return Some(format!("{:?} ({:?}) is written by Propel", a.dest, a.role));
        }
        // A default file can be replaced, never turned into a directory.
        if let Some(d) = DEFAULT_FILES
            .iter()
            .find(|(d, _)| a.dest.strip_prefix(d).is_some_and(|rest| rest.starts_with('/')))
        {
            return Some(format!(
                "{:?} ({:?}) is inside {:?}, a file Propel writes unless an input replaces it",
                a.dest, a.role, d.0
            ));
        }
        let mut parent = Path::new(&a.dest).parent();
        while let Some(p) = parent.filter(|p| !p.as_os_str().is_empty()) {
            if let Some(role) = p.to_str().and_then(|p| by_dest.get(p)) {
                return Some(format!(
                    "{:?} ({:?}) is inside {:?} ({role:?}); one input cannot write into another",
                    a.dest,
                    a.role,
                    p.display().to_string()
                ));
            }
            parent = p.parent();
        }
    }
    None
}

impl ResolvedRecipe {
    /// The bake input, so the EULA must be accepted (`validate_for_build`). Everything in the
    /// result is JCS-safe, which makes [`Self::recipe_hash`] infallible.
    pub fn new(recipe: &Recipe, res: &Resolution) -> Result<Self> {
        recipe.validate_for_build(None)?;
        let invalid = |msg: String| PropelError::recipe_invalid(None, msg);
        if let Build::Number(n) = recipe.server.build
            && n != res.server_build
        {
            return Err(invalid(format!(
                "server.type: recipe pins build {n}, resolution found {}",
                res.server_build
            )));
        }
        if let Some(pinned) = recipe.server.sha256
            && pinned != res.server_sha256
        {
            return Err(invalid(format!(
                "server.sha256: recipe pins {pinned}, download is {}",
                res.server_sha256
            )));
        }
        let mut file_digests: BTreeMap<&str, Sha256Hex> =
            res.files.iter().map(|f| (f.dest.as_str(), f.sha256)).collect();
        if file_digests.len() != res.files.len() || file_digests.len() != recipe.files.len() {
            return Err(PropelError::internal(format!(
                "resolution has {} file digests for {} [[files]] entries",
                res.files.len(),
                recipe.files.len()
            )));
        }
        if res.world.is_some() != recipe.world.is_some() {
            return Err(PropelError::internal(
                "resolution world digest does not match recipe [world]",
            ));
        }

        let mut properties = default_properties();
        properties.extend(recipe.server.properties.clone());

        let mut artifacts = vec![Artifact {
            role: ArtifactRole::ServerJar,
            dest: propel_proto::guest::SERVER_JAR.into(),
            sha256: res.server_sha256,
        }];
        for p in &res.plugins {
            let file = p.dest.strip_prefix("plugins/");
            if file.is_none_or(|f| f.is_empty() || f.contains('/')) {
                return Err(PropelError::internal(format!(
                    "plugin dest {:?} must be plugins/<file>",
                    p.dest
                )));
            }
            artifacts.push(Artifact {
                role: ArtifactRole::Plugin,
                dest: p.dest.clone(),
                sha256: p.sha256,
            });
        }
        for f in &recipe.files {
            let dest = normalize_dest(&f.dest).expect("validated");
            let sha256 = file_digests.remove(dest.as_str()).ok_or_else(|| {
                PropelError::internal(format!("resolution has no digest for [[files]] dest {dest:?}"))
            })?;
            artifacts.push(Artifact {
                role: ArtifactRole::File,
                dest,
                sha256,
            });
        }
        if let Some(sha) = res.world {
            artifacts.push(Artifact {
                role: ArtifactRole::World,
                dest: level_name(&properties),
                sha256: sha,
            });
        }
        if let Some(a) = artifacts
            .iter()
            .find(|a| normalize_dest(&a.dest).as_deref() != Some(a.dest.as_str()))
        {
            return Err(PropelError::internal(format!(
                "artifact dest {:?} is not a canonical path inside the server dir",
                a.dest
            )));
        }
        artifacts.sort_by(|a, b| a.dest.cmp(&b.dest).then(a.role.cmp(&b.role)));
        if let Some(w) = artifacts.windows(2).find(|w| w[0].dest == w[1].dest) {
            return Err(invalid(format!(
                "two inputs write {:?} ({:?} and {:?})",
                w[0].dest, w[0].role, w[1].role
            )));
        }
        if let Some(problem) = dest_conflict(&artifacts) {
            return Err(invalid(problem));
        }

        let heap_mib = recipe.heap_mib();
        let snap = &recipe.snapshot;
        let resolved = ResolvedRecipe {
            recipe_schema: RESOLVED_SCHEMA,
            server: ResolvedServer {
                kind: recipe.server.kind.clone(),
                version: recipe.server.version.clone(),
                build: res.server_build,
                sha256: res.server_sha256,
            },
            defaults: default_files_for(&artifacts)
                .into_iter()
                .map(|(d, body)| (d.to_owned(), Sha256Hex::of(body.as_bytes())))
                .collect(),
            artifacts,
            properties,
            vm: recipe.vm.clone(),
            java: ResolvedJava {
                heap_mib,
                args: jvm_args(heap_mib, &recipe.java.args),
            },
            network: ResolvedNetwork {
                ports: recipe.network.ports.clone(),
                egress: recipe.network.egress.clone(),
                dns: match recipe.network.egress {
                    Egress::Nat if recipe.network.dns.is_empty() => propel_proto::guest::DEFAULT_NAT_DNS
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    Egress::Nat => recipe.network.dns.clone(),
                    _ => Vec::new(),
                },
            },
            snapshot: ResolvedSnapshot {
                ready: snap.ready.clone(),
                warmup: snap
                    .warmup
                    .iter()
                    .map(|w| ResolvedWarmup {
                        line: w.line.clone(),
                        expect: w.expect.clone(),
                        timeout_ms: w.timeout.as_millis(),
                    })
                    .collect(),
                settle_ms: snap.settle.as_millis(),
                prep: snap.prep,
                max_age_s: snap.max_age.as_secs(),
                debug_exec: snap.debug_exec,
                warmup_join: recipe.warmup_join(),
            },
        };
        crate::jcs::canonical_bytes(&resolved).map_err(|e| invalid(e.to_string()))?;
        Ok(resolved)
    }

    /// `sha256(JCS(self))`.
    pub fn recipe_hash(&self) -> Digest {
        crate::jcs::digest(self).expect("resolved recipes contain only JCS-safe values")
    }

    /// The RFC 8785 canonical JSON, as written to `recipes/<recipe_hash>/recipe.json`.
    pub fn canonical_json(&self) -> Vec<u8> {
        crate::jcs::canonical_bytes(self).expect("resolved recipes contain only JCS-safe values")
    }

    /// `.propel/launch.json` of the baked server image: the JVM arguments, the guest network,
    /// the tmpfs sizes and `debug_exec`.
    pub fn launch_config(&self) -> LaunchConfig {
        let mut launch = LaunchConfig::new(self.java.args.clone());
        launch.network = LaunchNetwork {
            egress: match self.network.egress {
                Egress::Nat => LaunchEgress::Nat,
                _ => LaunchEgress::None,
            },
            dns: self
                .network
                .dns
                .iter()
                .map(|d| d.parse().expect("validated: IPv4 nameservers"))
                .collect(),
        };
        launch.vm = LaunchVm {
            run_mib: self.vm.run_mib,
            tmp_mib: self.vm.tmp_mib,
        };
        launch.debug_exec = self.snapshot.debug_exec;
        launch
    }

    /// The files Propel writes with a default the recipe may replace (server-dir path → content):
    /// the [`DEFAULT_FILES`] no input lands on ([`DEFAULT_BUKKIT_YML`] unless one is `bukkit.yml`).
    pub fn default_files(&self) -> BTreeMap<&'static str, &'static str> {
        default_files_for(&self.artifacts)
    }

    /// The part of the resolved recipe that ends up inside the baked server image: every input
    /// file, the server properties, the [`Self::default_files`], and everything
    /// [`Self::launch_config`] writes. The VM shape
    /// (`memory_mib`, `vcpus` — except through the heap they default), the extra ports and the
    /// snapshot steps are not in it: changing them re-snapshots but never re-bakes.
    pub fn server_content(&self) -> Value {
        json!({
            "recipe_schema": self.recipe_schema,
            "server": self.server,
            "artifacts": self.artifacts,
            "properties": self.properties,
            "defaults": self.default_files(),
            "launch": self.launch_config(),
        })
    }

    /// The bake cache key (spec §5.3): `sha256(JCS(server content) ‖ assets_hash)`, where
    /// `assets_hash` contributes its 32 raw bytes. It names `images/sha256-<hex>.ext4`: the same
    /// inputs on the same runtime assets always reuse one baked image.
    pub fn bake_key(&self, assets_hash: &Digest) -> Digest {
        let mut bytes = crate::jcs::canonical_bytes(&self.server_content())
            .expect("resolved recipes contain only JCS-safe values");
        bytes.extend_from_slice(&assets_hash.0);
        Digest::of(&bytes)
    }
}

#[cfg(test)]
mod tests;
