//! `propel.toml` — the recipe (spec §5.3).
//!
//! Parsing is strict (`deny_unknown_fields` everywhere): a typo in a recipe is an error, not a
//! silently ignored key. [`Recipe::validate`] checks cross-field rules; [`Recipe::validate_for_build`]
//! additionally requires the explicit EULA acceptance.

use crate::duration::HumanDuration;
use crate::{PropelError, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

pub const RECIPE_SCHEMA: u32 = 1;
pub const RECIPE_FILE: &str = "propel.toml";
pub const GAME_PORT: u16 = 25565;
/// 20 pre-bound host ports per slot: the game port plus up to 19 extra (spec §4.3).
pub const MAX_EXTRA_PORTS: usize = 19;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub schema: u32,
    /// Default snapshot name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub server: Server,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<Plugin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileCopy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world: Option<World>,
    #[serde(default)]
    pub vm: Vm,
    #[serde(default)]
    pub java: Java,
    #[serde(default)]
    pub network: Network,
    #[serde(default)]
    pub snapshot: SnapshotSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerType {
    Paper,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    #[serde(rename = "type")]
    pub kind: ServerType,
    pub version: String,
    pub build: Build,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<crate::digest::Sha256Hex>,
    /// Explicit Mojang EULA acceptance. Required; never implied.
    pub eula: bool,
    /// Merged over Propel's defaults (`online-mode=false`, `white-list=false`, `enable-rcon=false`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, PropertyValue>,
}

/// `build = 273` or `build = "latest-stable"` (resolved at build time, recorded in `propel.lock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build {
    Number(u32),
    LatestStable,
}

impl Serialize for Build {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Build::Number(n) => s.serialize_u32(*n),
            Build::LatestStable => s.serialize_str("latest-stable"),
        }
    }
}

impl<'de> Deserialize<'de> for Build {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Build;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a build number or \"latest-stable\"")
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Build, E> {
                u32::try_from(v)
                    .map(Build::Number)
                    .map_err(|_| E::custom("build number out of range"))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Build, E> {
                u64::try_from(v)
                    .map_err(|_| E::custom("build number must be positive"))
                    .and_then(|v| self.visit_u64(v))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Build, E> {
                if v == "latest-stable" {
                    Ok(Build::LatestStable)
                } else {
                    Err(E::custom(format!(
                        "unknown build {v:?}: expected a number or \"latest-stable\""
                    )))
                }
            }
        }
        d.deserialize_any(V)
    }
}

/// A `server.properties` value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PropertyValue {
    Bool(bool),
    Int(i64),
    String(String),
}

impl fmt::Display for PropertyValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PropertyValue::Bool(b) => write!(f, "{b}"),
            PropertyValue::Int(i) => write!(f, "{i}"),
            PropertyValue::String(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum Plugin {
    /// Exact Modrinth version number, resolved to file URL + sha512 via Modrinth v2.
    Modrinth { project: String, version: String },
    Url {
        url: String,
        sha256: crate::digest::Sha256Hex,
    },
    /// A single `.jar`, or a directory whose `*.jar` entries (non-recursive) are all included.
    Path { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCopy {
    pub src: String,
    pub dest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct World {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Vm {
    pub memory_mib: u32,
    pub vcpus: u32,
    pub run_mib: u32,
    pub tmp_mib: u32,
}

impl Default for Vm {
    fn default() -> Self {
        Self {
            memory_mib: 2048,
            vcpus: 2,
            run_mib: 768,
            tmp_mib: 256,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Java {
    /// `-Xms` = `-Xmx`. Default `memory_mib / 2`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heap: Option<MemSize>,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Egress {
    #[default]
    None,
    Nat,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Network {
    /// Extra guest ports (the game port 25565 is always exposed).
    pub ports: Vec<u16>,
    pub egress: Egress,
    /// Used only when `egress = "nat"`.
    pub dns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SnapshotSpec {
    pub ready: ReadyCondition,
    pub warmup: Vec<Warmup>,
    pub settle: HumanDuration,
    /// `GC.run` + `drop_caches` before pause (needs `init_on_free=1`).
    pub prep: bool,
    pub max_age: HumanDuration,
    pub debug_exec: bool,
}

impl Default for SnapshotSpec {
    fn default() -> Self {
        Self {
            ready: ReadyCondition::Slp,
            warmup: Vec::new(),
            settle: HumanDuration::from_secs(20),
            prep: true,
            max_age: HumanDuration::from_secs(7 * 86_400),
            debug_exec: true,
        }
    }
}

fn ten_s() -> HumanDuration {
    HumanDuration::from_secs(10)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Warmup {
    pub line: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    #[serde(default = "ten_s")]
    pub timeout: HumanDuration,
}

/// `ready = "slp"` or `ready = "log:<regex>"`; both also require Paper's `Done (` line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReadyCondition {
    #[default]
    Slp,
    Log(String),
}

impl fmt::Display for ReadyCondition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadyCondition::Slp => f.write_str("slp"),
            ReadyCondition::Log(re) => write!(f, "log:{re}"),
        }
    }
}

impl Serialize for ReadyCondition {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ReadyCondition {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        match s.as_str() {
            "slp" => Ok(ReadyCondition::Slp),
            _ => match s.strip_prefix("log:") {
                Some(re) if !re.is_empty() => Ok(ReadyCondition::Log(re.to_owned())),
                _ => Err(serde::de::Error::custom(format!(
                    "ready {s:?}: expected \"slp\" or \"log:<regex>\""
                ))),
            },
        }
    }
}

/// A JVM memory size (`1G`, `1536M`), stored in MiB, displayed in the largest exact unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MemSize {
    pub mib: u32,
}

impl fmt::Display for MemSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.mib.is_multiple_of(1024) && self.mib > 0 {
            write!(f, "{}G", self.mib / 1024)
        } else {
            write!(f, "{}M", self.mib)
        }
    }
}

impl std::str::FromStr for MemSize {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("invalid size {s:?}: expected e.g. \"1G\" or \"1536M\"");
        let (num, mult) = match s.as_bytes().last() {
            Some(b'G' | b'g') => (&s[..s.len() - 1], 1024u64),
            Some(b'M' | b'm') => (&s[..s.len() - 1], 1),
            _ => return Err(bad()),
        };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let mib = num
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(mult))
            .ok_or_else(bad)?;
        let mib = u32::try_from(mib).map_err(|_| bad())?;
        if mib == 0 {
            return Err(bad());
        }
        Ok(MemSize { mib })
    }
}

impl Serialize for MemSize {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MemSize {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

/// Snapshot/instance names: `[a-z0-9][a-z0-9._-]{0,62}` (they appear in paths and URLs).
pub fn validate_name(name: &str) -> std::result::Result<(), String> {
    let first_ok = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let ok = first_ok
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!("{name:?} must match [a-z0-9][a-z0-9._-]{{0,62}}"))
    }
}

/// JVM flags Propel owns or that are proven harmful (spec §4.2).
fn java_arg_problem(arg: &str) -> Option<&'static str> {
    let a = arg.trim();
    if a == "-XX:+UseZGC" {
        Some("ZGC is not supported in v0.1 (OOM at -Xmx3G in 4 GiB, 2x G1 MSPT); use the default G1")
    } else if a == "-XX:+AlwaysPreTouch" {
        Some("AlwaysPreTouch pulls the whole heap back in on every restore")
    } else if a.starts_with("-XX:G1PeriodicGCInterval") {
        Some("G1PeriodicGCInterval pulls the whole heap back in on wake")
    } else if a.starts_with("-Xms") || a.starts_with("-Xmx") {
        Some("set the heap with java.heap (Propel sets -Xms = -Xmx)")
    } else if a.starts_with("-javaagent:") && a.contains("propel-guard-agent") {
        Some("the guard agent is always installed by Propel; a second copy re-rewrites java.util.Timer")
    } else if a.starts_with("-Djava.security.properties=") {
        Some("Propel owns java.security.properties (DNS cache TTL override)")
    } else if a.starts_with("-XX:+UseSerialGC")
        || a.starts_with("-XX:+UseParallelGC")
        || a.starts_with("-XX:+UseShenandoahGC")
    {
        Some("only G1 is measured for snapshot/restore in v0.1")
    } else {
        None
    }
}

fn is_safe_relative(p: &str) -> bool {
    let path = Path::new(p);
    !p.is_empty()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

impl Recipe {
    /// Parses `propel.toml` text. `origin` (a file path) is used in error messages.
    pub fn from_toml(text: &str, origin: Option<&str>) -> Result<Self> {
        let recipe: Recipe = toml::from_str(text).map_err(|e| PropelError::RecipeInvalid {
            path: origin.map(str::to_owned),
            problems: vec![
                e.message().to_owned()
                    + &e.span()
                        .map(|s| format!(" (at byte {})", s.start))
                        .unwrap_or_default(),
            ],
        })?;
        Ok(recipe)
    }

    pub fn to_toml(&self) -> String {
        toml::to_string(self).expect("recipes always serialise")
    }

    /// Heap in MiB with the default applied.
    pub fn heap_mib(&self) -> u32 {
        self.java.heap.map_or(self.vm.memory_mib / 2, |h| h.mib)
    }

    /// Structural validation; every problem is reported at once.
    pub fn validate(&self, origin: Option<&str>) -> Result<()> {
        Self::verdict(origin, self.problems())
    }

    /// [`Self::validate`] plus the explicit EULA acceptance `propel build` requires (reported first).
    pub fn validate_for_build(&self, origin: Option<&str>) -> Result<()> {
        let mut p = self.problems();
        if !self.server.eula {
            p.insert(
                0,
                "server.eula: must be true — accept the Minecraft EULA (https://aka.ms/MinecraftEULA) \
                 by setting `eula = true`"
                    .to_owned(),
            );
        }
        Self::verdict(origin, p)
    }

    fn verdict(origin: Option<&str>, problems: Vec<String>) -> Result<()> {
        if problems.is_empty() {
            Ok(())
        } else {
            Err(PropelError::RecipeInvalid {
                path: origin.map(str::to_owned),
                problems,
            })
        }
    }

    /// Every structural problem, as `"<toml path>: <what is wrong>"`.
    fn problems(&self) -> Vec<String> {
        let mut p: Vec<String> = Vec::new();
        if self.schema != RECIPE_SCHEMA {
            p.push(format!("schema: must be {RECIPE_SCHEMA}, got {}", self.schema));
        }
        if let Some(n) = &self.name
            && let Err(e) = validate_name(n)
        {
            p.push(format!("name: {e}"));
        }
        if self.server.version.trim().is_empty() {
            p.push("server.version: must not be empty".into());
        }
        if self.server.build == Build::Number(0) {
            p.push("server.build: must be ≥ 1 or \"latest-stable\"".into());
        }
        for (i, pl) in self.plugins.iter().enumerate() {
            match pl {
                Plugin::Modrinth { project, version } => {
                    if project.trim().is_empty() || version.trim().is_empty() {
                        p.push(format!(
                            "plugins[{i}]: modrinth needs project and an exact version"
                        ));
                    }
                }
                Plugin::Url { url, .. } => {
                    if !url.starts_with("https://") && !url.starts_with("http://") {
                        p.push(format!("plugins[{i}].url: must be http(s)"));
                    }
                }
                Plugin::Path { path } => {
                    if path.trim().is_empty() {
                        p.push(format!("plugins[{i}].path: must not be empty"));
                    }
                }
            }
        }
        let mut dests = BTreeSet::new();
        for (i, f) in self.files.iter().enumerate() {
            if f.src.trim().is_empty() {
                p.push(format!("files[{i}].src: must not be empty"));
            }
            if !is_safe_relative(&f.dest) {
                p.push(format!(
                    "files[{i}].dest: must be a relative path inside the server dir"
                ));
            } else if !dests.insert(f.dest.as_str()) {
                p.push(format!("files[{i}].dest: duplicate {:?}", f.dest));
            }
        }
        if let Some(w) = &self.world
            && w.path.trim().is_empty()
        {
            p.push("world.path: must not be empty".into());
        }
        let vm = &self.vm;
        if !(512..=262_144).contains(&vm.memory_mib) || !vm.memory_mib.is_multiple_of(2) {
            p.push("vm.memory_mib: must be an even number in 512..=262144".into());
        }
        if !(1..=64).contains(&vm.vcpus) {
            p.push("vm.vcpus: must be in 1..=64".into());
        }
        if vm.run_mib < 64 {
            p.push("vm.run_mib: must be ≥ 64".into());
        }
        if vm.tmp_mib < 16 {
            p.push("vm.tmp_mib: must be ≥ 16".into());
        }
        if self.heap_mib() >= vm.memory_mib {
            p.push(format!(
                "java.heap: {} must be smaller than vm.memory_mib ({} MiB)",
                self.heap_mib(),
                vm.memory_mib
            ));
        }
        for (i, a) in self.java.args.iter().enumerate() {
            if let Some(why) = java_arg_problem(a) {
                p.push(format!("java.args[{i}] {a:?}: {why}"));
            }
        }
        let net = &self.network;
        if net.ports.len() > MAX_EXTRA_PORTS {
            p.push(format!("network.ports: at most {MAX_EXTRA_PORTS} extra ports"));
        }
        let mut seen = BTreeSet::new();
        for port in &net.ports {
            if *port == 0 || *port == GAME_PORT {
                p.push(format!(
                    "network.ports: {port} is not allowed (the game port is always exposed)"
                ));
            } else if !seen.insert(port) {
                p.push(format!("network.ports: duplicate {port}"));
            }
        }
        for d in &net.dns {
            if d.parse::<std::net::IpAddr>().is_err() {
                p.push(format!("network.dns: {d:?} is not an IP address"));
            }
        }
        let snap = &self.snapshot;
        if let ReadyCondition::Log(re) = &snap.ready
            && let Err(e) = regex::Regex::new(re)
        {
            p.push(format!("snapshot.ready: invalid regex: {e}"));
        }
        for (i, w) in snap.warmup.iter().enumerate() {
            if w.line.trim().is_empty() || w.line.contains('\n') {
                p.push(format!(
                    "snapshot.warmup[{i}].line: must be one non-empty console line"
                ));
            }
            if let Some(re) = &w.expect
                && let Err(e) = regex::Regex::new(re)
            {
                p.push(format!("snapshot.warmup[{i}].expect: invalid regex: {e}"));
            }
            if w.timeout.as_millis() == 0 {
                p.push(format!("snapshot.warmup[{i}].timeout: must be > 0"));
            }
        }
        if snap.max_age.as_millis() < 60_000 {
            p.push("snapshot.max_age: must be ≥ 1m".into());
        }
        p
    }
}

/// Expands a `source = "path"` plugin relative to the recipe directory: a `.jar` file yields
/// itself; a directory yields its `*.jar` entries (non-recursive, sorted by file name).
pub fn expand_path_plugin(recipe_dir: &Path, path: &str, origin: Option<&str>) -> Result<Vec<PathBuf>> {
    let full = recipe_dir.join(path);
    let is_jar = |p: &Path| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("jar"));
    let invalid = |msg: String| PropelError::RecipeInvalid {
        path: origin.map(str::to_owned),
        problems: vec![msg],
    };
    let meta = std::fs::metadata(&full).map_err(|e| invalid(format!("plugins path {path:?}: {e}")))?;
    if meta.is_file() {
        return if is_jar(&full) {
            Ok(vec![full])
        } else {
            Err(invalid(format!("plugins path {path:?}: not a .jar file")))
        };
    }
    let mut jars = Vec::new();
    for entry in std::fs::read_dir(&full).map_err(|e| invalid(format!("plugins path {path:?}: {e}")))? {
        let entry = entry.map_err(|e| invalid(format!("plugins path {path:?}: {e}")))?;
        let p = entry.path();
        if is_jar(&p) && p.is_file() {
            jars.push(p);
        }
    }
    if jars.is_empty() {
        return Err(invalid(format!(
            "plugins path {path:?}: directory contains no .jar files"
        )));
    }
    jars.sort();
    Ok(jars)
}

#[cfg(test)]
pub(crate) mod tests;
