//! The resolved recipe and its `recipe_hash` (spec §5.3).
//!
//! Resolution (Fill v3, Modrinth, blob uploads — M3a) produces a [`Resolution`]: the concrete
//! build number and the sha256 of every input. [`ResolvedRecipe::new`] combines it with the
//! [`Recipe`] into a fully explicit, default-applied description of the server, and
//! `recipe_hash = sha256(JCS(resolved recipe))`.
//!
//! What is *not* hashed: the recipe `name` (a label — renaming must not invalidate a snapshot),
//! TOML formatting/key order, and the declaration order of plugins/files (artifacts are sorted by
//! destination, which also makes duplicate destinations an error).

use crate::digest::{Digest, Sha256Hex};
use crate::recipe::{Build, Egress, PropertyValue, ReadyCondition, Recipe, ServerType, Vm};
use crate::{PropelError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const RESOLVED_SCHEMA: u32 = 1;
pub const GUARD_AGENT_GUEST_PATH: &str = "/opt/propel/propel-guard-agent.jar";
pub const JAVA_SECURITY_GUEST_PATH: &str = "/opt/propel/java.security.override";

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

/// Concrete inputs found by resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub server_build: u32,
    pub server_sha256: Sha256Hex,
    /// Every plugin jar (a `path` directory contributes one entry per jar).
    pub plugins: Vec<ResolvedFile>,
    /// One digest per recipe `[[files]]` entry, in recipe order.
    pub files: Vec<Sha256Hex>,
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
    pub ready: String,
    pub warmup: Vec<ResolvedWarmup>,
    pub settle_ms: u64,
    pub prep: bool,
    pub max_age_s: u64,
    pub debug_exec: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedRecipe {
    pub recipe_schema: u32,
    pub server: ResolvedServer,
    /// Sorted by `dest`.
    pub artifacts: Vec<Artifact>,
    pub properties: BTreeMap<String, PropertyValue>,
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
        format!("-javaagent:{GUARD_AGENT_GUEST_PATH}"),
        "-Dsun.net.inetaddr.ttl=0".to_owned(),
        format!("-Djava.security.properties={JAVA_SECURITY_GUEST_PATH}"),
    ];
    args.extend(extra.iter().cloned());
    args
}

impl ResolvedRecipe {
    pub fn new(recipe: &Recipe, res: &Resolution) -> Result<Self> {
        recipe.validate(None)?;
        let invalid = |msg: String| PropelError::RecipeInvalid {
            path: None,
            problems: vec![msg],
        };
        if let Build::Number(n) = recipe.server.build
            && n != res.server_build
        {
            return Err(invalid(format!(
                "server.build: recipe pins {n}, resolution found {}",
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
        if res.files.len() != recipe.files.len() {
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
        let level_name = match properties.get("level-name") {
            Some(v) => v.to_string(),
            None => "world".to_owned(),
        };

        let mut artifacts = vec![Artifact {
            role: ArtifactRole::ServerJar,
            dest: "paper.jar".into(),
            sha256: res.server_sha256,
        }];
        for p in &res.plugins {
            if !p.dest.starts_with("plugins/")
                || p.dest.len() <= "plugins/".len()
                || p.dest[8..].contains('/')
            {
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
        for (f, sha) in recipe.files.iter().zip(&res.files) {
            artifacts.push(Artifact {
                role: ArtifactRole::File,
                dest: f.dest.clone(),
                sha256: *sha,
            });
        }
        if let Some(sha) = res.world {
            artifacts.push(Artifact {
                role: ArtifactRole::World,
                dest: level_name,
                sha256: sha,
            });
        }
        artifacts.sort_by(|a, b| a.dest.cmp(&b.dest).then(a.role.cmp(&b.role)));
        if let Some(w) = artifacts.windows(2).find(|w| w[0].dest == w[1].dest) {
            return Err(invalid(format!(
                "two inputs write {:?} ({:?} and {:?})",
                w[0].dest, w[0].role, w[1].role
            )));
        }

        let heap_mib = recipe.heap_mib();
        let snap = &recipe.snapshot;
        Ok(ResolvedRecipe {
            recipe_schema: RESOLVED_SCHEMA,
            server: ResolvedServer {
                kind: recipe.server.kind,
                version: recipe.server.version.clone(),
                build: res.server_build,
                sha256: res.server_sha256,
            },
            artifacts,
            properties,
            vm: recipe.vm.clone(),
            java: ResolvedJava {
                heap_mib,
                args: jvm_args(heap_mib, &recipe.java.args),
            },
            network: ResolvedNetwork {
                ports: recipe.network.ports.clone(),
                egress: recipe.network.egress,
                dns: match recipe.network.egress {
                    Egress::Nat if recipe.network.dns.is_empty() => vec!["1.1.1.1".to_owned()],
                    Egress::Nat => recipe.network.dns.clone(),
                    Egress::None => Vec::new(),
                },
            },
            snapshot: ResolvedSnapshot {
                ready: match &snap.ready {
                    ReadyCondition::Slp => "slp".to_owned(),
                    r @ ReadyCondition::Log(_) => r.to_string(),
                },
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
            },
        })
    }

    /// `sha256(JCS(self))`.
    pub fn recipe_hash(&self) -> Digest {
        crate::jcs::digest(self).expect("resolved recipes contain only JCS-safe values")
    }

    /// The RFC 8785 canonical JSON, as written to `recipes/<recipe_hash>/recipe.json`.
    pub fn canonical_json(&self) -> Vec<u8> {
        crate::jcs::canonical_bytes(self).expect("resolved recipes contain only JCS-safe values")
    }
}

#[cfg(test)]
mod tests;
