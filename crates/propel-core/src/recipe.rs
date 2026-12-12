//! `propel.toml` — the recipe (spec §5.3).
//!
//! Parsing is strict (`deny_unknown_fields` everywhere): a typo in a recipe is an error, not a
//! silently ignored key. [`Recipe::validate`] checks cross-field rules; [`Recipe::validate_for_build`]
//! additionally requires the explicit EULA acceptance.
//!
//! The server is one string, `<software>@<version>[#<build>]`, and plugins may be shorthand
//! strings:
//!
//! ```toml
//! [server]
//! type    = "paper@26.3"      # latest stable; "paper@26.3#273" pins build 273
//! eula    = true
//! plugins = ["./plugins", "modrinth:luckperms@5.5.71"]
//! ```
//!
//! [`expand_shorthand`] rewrites the plugin shorthand into the full schema before
//! deserialisation, so everything downstream — validation, `recipe_hash`, the lock — sees one
//! shape; it also refuses the pre-v0.1 `paper = …` / `version` / `build` keys with the
//! `type = "paper@…"` that replaces them. `schema` defaults to 1. `eula` is never defaulted: a
//! recipe without it is refused with the fix.

use crate::duration::HumanDuration;
use crate::{PropelError, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

pub const RECIPE_SCHEMA: u32 = 1;
pub const RECIPE_FILE: &str = "propel.toml";
pub use propel_proto::guest::GAME_PORT;
/// Host ports pre-bound per network slot (spec §4.3): the game port plus the extra ports.
pub const PORTS_PER_SLOT: u16 = 20;
pub const MAX_EXTRA_PORTS: usize = PORTS_PER_SLOT as usize - 1;
/// `[vm]` defaults; the memory size is also the working set `--memory-backing auto` sizes for.
pub const DEFAULT_MEMORY_MIB: u32 = 2048;
pub const DEFAULT_VCPUS: u32 = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    #[serde(default = "schema_v1")]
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

fn schema_v1() -> u32 {
    RECIPE_SCHEMA
}

propel_proto::open_enum!(
    /// Open so a newer snapshot's server type reads as unsupported; a recipe rejects `Other`.
    pub ServerType { Paper => "paper" }
);

/// `[server]`. In TOML (and the JSON a client sends) the software, version and build are one
/// string, `type = "paper@26.3#273"` ([`parse_server_type`]); in memory they are separate fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ServerToml", into = "ServerToml")]
pub struct Server {
    pub kind: ServerType,
    pub version: String,
    pub build: Build,
    pub sha256: Option<crate::digest::Sha256Hex>,
    /// Explicit Mojang EULA acceptance. Required; never implied.
    pub eula: bool,
    /// Merged over Propel's defaults (`online-mode=false`, `white-list=false`, `enable-rcon=false`).
    pub properties: BTreeMap<String, PropertyValue>,
}

impl Server {
    /// The `type` string: `paper@26.3`, or `paper@26.3#273` with a pinned build.
    pub fn type_spec(&self) -> String {
        match self.build {
            Build::LatestStable => format!("{}@{}", self.kind, self.version),
            Build::Number(n) => format!("{}@{}#{n}", self.kind, self.version),
        }
    }
}

/// `[server]` as written.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerToml {
    #[serde(rename = "type")]
    spec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<crate::digest::Sha256Hex>,
    eula: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    properties: BTreeMap<String, PropertyValue>,
}

impl TryFrom<ServerToml> for Server {
    type Error = String;
    fn try_from(t: ServerToml) -> std::result::Result<Server, String> {
        let (kind, version, build) = parse_server_type(&t.spec)?;
        Ok(Server {
            kind,
            version,
            build,
            sha256: t.sha256,
            eula: t.eula,
            properties: t.properties,
        })
    }
}

impl From<Server> for ServerToml {
    fn from(s: Server) -> ServerToml {
        ServerToml {
            spec: s.type_spec(),
            sha256: s.sha256,
            eula: s.eula,
            properties: s.properties,
        }
    }
}

/// The build of a `type = "paper@<version>[#<build>]"`: pinned, or the newest stable one
/// (resolved at build time and recorded in `propel.lock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build {
    Number(u32),
    LatestStable,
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
            memory_mib: DEFAULT_MEMORY_MIB,
            vcpus: DEFAULT_VCPUS,
            run_mib: propel_proto::guest::DEFAULT_RUN_MIB,
            tmp_mib: propel_proto::guest::DEFAULT_TMP_MIB,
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

propel_proto::open_enum!(
    /// Open so a newer snapshot's egress mode reads as unsupported; a recipe rejects `Other`.
    #[derive(Default)]
    pub Egress { #[default] None => "none", Nat => "nat" }
);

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
    /// One offline join of a throwaway player before the snapshot, so a restored server's first
    /// real join skips Paper's first-ever login and configuration (class loading, JIT). The join
    /// stops at `FinishConfiguration`, before Play, so Paper places no player and saves nothing;
    /// the build still scrubs the player's files. Default: on, unless `online-mode` or
    /// `white-list` is on ([`Recipe::warmup_join`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warmup_join: Option<bool>,
}

/// The default `snapshot.settle`: long enough for the post-boot burst (chunk saves, plugin
/// timers) to pass, short enough not to dominate a build.
pub const DEFAULT_SETTLE_SECS: u64 = 3;

impl Default for SnapshotSpec {
    fn default() -> Self {
        Self {
            ready: ReadyCondition::Slp,
            warmup: Vec::new(),
            settle: HumanDuration::from_secs(DEFAULT_SETTLE_SECS),
            prep: true,
            max_age: HumanDuration::from_secs(7 * 86_400),
            debug_exec: true,
            warmup_join: None,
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

/// A snapshot name: [`validate_name`], and not `snp_…`, which would read as an id prefix.
pub fn validate_snapshot_name(name: &str) -> std::result::Result<(), String> {
    validate_name(name)?;
    if name.starts_with(crate::store::SNAPSHOT_ID_PREFIX) {
        return Err(format!(
            "{name:?} must not start with `{}` (snapshot ids do)",
            crate::store::SNAPSHOT_ID_PREFIX
        ));
    }
    Ok(())
}

/// `snapshot.max_age` (or `--max-age`) problems: at least a minute, at most 2^53 ms.
pub fn max_age_problem(what: &str, d: HumanDuration) -> Option<String> {
    if d.as_millis() < 60_000 {
        return Some(format!("{what}: must be ≥ 1m"));
    }
    duration_problem(what, d)
}

/// JVM flags Propel owns or that are proven harmful (spec §4.2).
pub fn java_arg_problem(arg: &str) -> Option<&'static str> {
    let a = arg.trim();
    if !arg.starts_with('-') {
        // `java <args> -jar paper.jar`: a word that isn't an option is the main class.
        Some("not a JVM option (it must start with `-`; anything else is read as the main class)")
    } else if a == "-XX:+UseZGC" {
        Some("ZGC is not supported in v0.1 (OOM at -Xmx3G in 4 GiB, 2x G1 MSPT); use the default G1")
    } else if a == "-XX:+AlwaysPreTouch" {
        Some("AlwaysPreTouch pulls the whole heap back in on every restore")
    } else if a.starts_with("-XX:G1PeriodicGCInterval") {
        Some("G1PeriodicGCInterval pulls the whole heap back in on wake")
    } else if [
        "-Xms",
        "-Xmx",
        "-XX:MaxHeapSize=",
        "-XX:InitialHeapSize=",
        "-XX:MinHeapSize=",
    ]
    .iter()
    .any(|f| a.starts_with(f))
    {
        Some("set the heap with java.heap (Propel sets -Xms = -Xmx)")
    } else if a.starts_with("-javaagent:") && a.contains(crate::assets::rootfs::AGENT_FILE_STEM) {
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

/// The default `java.heap`: half the VM's memory.
pub fn default_heap_mib(memory_mib: u32) -> u32 {
    memory_mib / 2
}

/// `server.properties` key Paper listens on; the guest's game port is fixed, so it's Propel's.
pub const SERVER_PORT: &str = "server-port";

/// What is wrong with a list of extra guest ports (each problem without a field prefix): more
/// than [`MAX_EXTRA_PORTS`], port 0 or the game port, or duplicates.
pub fn port_problems(ports: &[u16]) -> Vec<String> {
    let mut p = Vec::new();
    if ports.len() > MAX_EXTRA_PORTS {
        p.push(format!("at most {MAX_EXTRA_PORTS} extra ports"));
    }
    let mut seen = BTreeSet::new();
    for port in ports {
        if *port == 0 || *port == GAME_PORT {
            p.push(format!("{port} is not allowed (the game port is always exposed)"));
        } else if !seen.insert(port) {
            p.push(format!("duplicate {port}"));
        }
    }
    p
}

/// A destination inside the server dir in canonical form (`./a//b/` → `a/b`), or `None` when it
/// is empty, the server dir itself, absolute, or climbs out with `..`. Destinations are compared
/// and hashed in this form, so spelling variants can neither dodge the duplicate check nor change
/// `recipe_hash`.
pub fn normalize_dest(p: &str) -> Option<String> {
    let mut parts = Vec::new();
    for c in Path::new(p).components() {
        match c {
            Component::Normal(n) => parts.push(n.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// A Paper version string as Fill names it (`26.3`, `1.21.11-rc3`): safe in a URL path.
pub fn valid_paper_version(v: &str) -> bool {
    !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// A recipe-relative input path (`plugins[].path`, `files[].src`, `world.path`) stays inside the
/// recipe directory lexically: relative, no `..`. ([`confine`] also follows symlinks.)
pub fn is_confined(p: &str) -> bool {
    !p.is_empty()
        && Path::new(p)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// `dir/rel`, canonical, refused when it resolves (through a symlink) outside `dir`. `what`
/// names the recipe field in the error.
pub fn confine(dir: &Path, rel: &str, what: &str, origin: Option<&str>) -> Result<PathBuf> {
    let invalid = |m: String| PropelError::recipe_invalid(origin, m);
    if !is_confined(rel) {
        return Err(invalid(format!("{what}: {rel:?} {OUTSIDE}")));
    }
    let base = dir
        .canonicalize()
        .map_err(|e| invalid(format!("the recipe directory {}: {e}", dir.display())))?;
    let full = dir
        .join(rel)
        .canonicalize()
        .map_err(|e| invalid(format!("{what}: {rel:?}: {e}")))?;
    within(&base, &full, what, rel, origin)?;
    Ok(full)
}

fn within(base: &Path, full: &Path, what: &str, rel: &str, origin: Option<&str>) -> Result<()> {
    if full.starts_with(base) {
        Ok(())
    } else {
        Err(PropelError::recipe_invalid(
            origin,
            format!(
                "{what}: {rel:?} resolves to {} through a symlink, outside the recipe directory; \
                 copy it in",
                full.display()
            ),
        ))
    }
}

const OUTSIDE: &str = "must be a relative path inside the recipe directory (no absolute path or `..`)";

/// Server-dir paths Propel writes itself: no input may write them, or anything under them.
pub const PROPEL_WRITES: &[&str] = &["eula.txt", "server.properties", ".propel"];

/// The `level-name` values that would put the world over one of the server's own files.
const RESERVED_LEVEL_NAMES: &[&str] = &[
    "plugins",
    propel_proto::guest::SERVER_JAR,
    "eula.txt",
    "server.properties",
    crate::resolved::BUKKIT_YML,
    ".propel",
    "logs",
    "libraries",
    "versions",
    "cache",
    "config",
];

/// Whether `dest` (normalized) is, or is under, one of [`PROPEL_WRITES`].
pub fn written_by_propel(dest: &str) -> bool {
    PROPEL_WRITES
        .iter()
        .any(|r| dest == *r || dest.strip_prefix(r).is_some_and(|rest| rest.starts_with('/')))
}

/// The world directory name (`level-name`): one plain path segment inside the server dir.
pub fn level_name(properties: &BTreeMap<String, PropertyValue>) -> String {
    properties
        .get("level-name")
        .map_or_else(|| "world".to_owned(), PropertyValue::to_string)
}

/// Whether `server.properties` key `key` is on, as Paper reads it: `Properties.load` drops the
/// whitespace after `=`, then `Boolean.parseBoolean` takes the string `true` in any case. An
/// absent key is `default`.
pub fn property_on(properties: &BTreeMap<String, PropertyValue>, key: &str, default: bool) -> bool {
    match properties.get(key) {
        None => default,
        Some(PropertyValue::Bool(b)) => *b,
        Some(PropertyValue::String(s)) => s
            .trim_start_matches([' ', '\t', '\x0c'])
            .eq_ignore_ascii_case("true"),
        Some(PropertyValue::Int(_)) => false,
    }
}

/// Durations are hashed as integer milliseconds, which JCS can represent only up to 2^53.
fn duration_problem(what: &str, d: HumanDuration) -> Option<String> {
    (d.as_millis() > crate::jcs::MAX_SAFE_INTEGER).then(|| format!("{what}: {d} is too long"))
}

impl Recipe {
    /// Parses `propel.toml` text. `origin` (a file path) is used in error messages.
    pub fn from_toml(text: &str, origin: Option<&str>) -> Result<Self> {
        let at = |e: toml::de::Error| {
            PropelError::recipe_invalid(
                origin,
                e.message().to_owned()
                    + &e.span()
                        .map(|s| format!(" (at byte {})", s.start))
                        .unwrap_or_default(),
            )
        };
        let mut table: toml::Table = toml::from_str(text).map_err(at)?;
        let expanded = expand_shorthand(&mut table).map_err(|problems| PropelError::RecipeInvalid {
            path: origin.map(str::to_owned),
            problems,
        })?;
        if let Some(toml::Value::Table(server)) = table.get("server")
            && !server.contains_key("eula")
        {
            return Err(PropelError::recipe_invalid(origin, EULA_MISSING));
        }
        if expanded {
            // The rewritten table has no source spans; its field names still say where.
            Recipe::deserialize(toml::Value::Table(table))
                .map_err(|e| PropelError::recipe_invalid(origin, e.message().to_owned()))
        } else {
            toml::from_str(text).map_err(at)
        }
    }

    pub fn to_toml(&self) -> String {
        toml::to_string(self).expect("recipes always serialise")
    }

    /// Heap in MiB with the default applied.
    pub fn heap_mib(&self) -> u32 {
        self.java
            .heap
            .map_or(default_heap_mib(self.vm.memory_mib), |h| h.mib)
    }

    /// Whether the server runs in online mode (Propel's default is offline).
    pub fn online_mode(&self) -> bool {
        property_on(&self.server.properties, "online-mode", false)
    }

    /// `snapshot.warmup_join` with its default applied: on for an offline server that admits
    /// anyone. An online-mode server can't take an offline join; a white-listed one would
    /// refuse the throwaway player (unless the recipe asks for the join explicitly).
    pub fn warmup_join(&self) -> bool {
        self.snapshot.warmup_join.unwrap_or_else(|| {
            !self.online_mode() && !property_on(&self.server.properties, "white-list", false)
        })
    }

    /// Structural validation; every problem is reported at once.
    pub fn validate(&self, origin: Option<&str>) -> Result<()> {
        Self::verdict(origin, self.problems())
    }

    /// [`Self::validate`] plus the explicit EULA acceptance `propel build` requires (reported first).
    pub fn validate_for_build(&self, origin: Option<&str>) -> Result<()> {
        let mut p = self.problems();
        if !self.server.eula {
            p.insert(0, EULA_FALSE.to_owned());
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
            && let Err(e) = validate_snapshot_name(n)
        {
            p.push(format!("name: {e}"));
        }
        if !self.server.kind.is_known() {
            p.push(format!(
                "server.type: unknown server software {:?} (supported: {})",
                self.server.kind.as_str(),
                ServerType::KNOWN.join(", ")
            ));
        }
        if !self.network.egress.is_known() {
            p.push(format!(
                "network.egress: unknown {:?} (supported: {})",
                self.network.egress.as_str(),
                Egress::KNOWN.join(", ")
            ));
        }
        if self.server.kind == ServerType::Paper && !valid_paper_version(&self.server.version) {
            p.push(format!(
                "server.type: {:?} is not a Paper version (e.g. \"paper@26.3\")",
                self.server.version
            ));
        }
        for (k, v) in &self.server.properties {
            if let PropertyValue::Int(i) = v
                && i.unsigned_abs() > crate::jcs::MAX_SAFE_INTEGER
            {
                p.push(format!(
                    "server.properties.{k}: {i} is out of range (|n| ≤ 2^53 − 1)"
                ));
            }
        }
        if self.server.properties.contains_key(SERVER_PORT) {
            p.push(format!(
                "server.properties.{SERVER_PORT}: the game port is always {GAME_PORT} in the guest"
            ));
        }
        let level = level_name(&self.server.properties);
        if normalize_dest(&level).is_none_or(|n| n != level) || level.contains('/') {
            p.push(format!(
                "server.properties.level-name: {level:?} must be one directory name inside the server dir"
            ));
        } else if RESERVED_LEVEL_NAMES.contains(&level.as_str()) {
            p.push(format!(
                "server.properties.level-name: {level:?} is one of the server's own files or \
                 directories; pick another world name"
            ));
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
                    } else if !is_confined(path) {
                        p.push(format!("plugins[{i}].path: {path:?} {OUTSIDE}"));
                    }
                }
            }
        }
        let mut dests = BTreeSet::new();
        for (i, f) in self.files.iter().enumerate() {
            if f.src.trim().is_empty() {
                p.push(format!("files[{i}].src: must not be empty"));
            } else if !is_confined(&f.src) {
                p.push(format!("files[{i}].src: {:?} {OUTSIDE}", f.src));
            }
            match normalize_dest(&f.dest) {
                None => p.push(format!(
                    "files[{i}].dest: must be a relative path inside the server dir"
                )),
                Some(d) if written_by_propel(&d) || d == propel_proto::guest::SERVER_JAR => {
                    p.push(format!("files[{i}].dest: {d:?} is written by Propel"));
                }
                Some(d) if !dests.insert(d.clone()) => {
                    p.push(format!("files[{i}].dest: duplicate {d:?}"));
                }
                Some(_) => {}
            }
        }
        if let Some(w) = &self.world {
            if w.path.trim().is_empty() {
                p.push("world.path: must not be empty".into());
            } else if !is_confined(&w.path) {
                p.push(format!("world.path: {:?} {OUTSIDE}", w.path));
            }
        }
        let vm = &self.vm;
        if !(512..=262_144).contains(&vm.memory_mib) || !vm.memory_mib.is_multiple_of(2) {
            p.push("vm.memory_mib: must be an even number in 512..=262144".into());
        }
        if !(1..=64).contains(&vm.vcpus) {
            p.push("vm.vcpus: must be in 1..=64".into());
        }
        let (min_run, min_tmp) = (propel_proto::guest::MIN_RUN_MIB, propel_proto::guest::MIN_TMP_MIB);
        if vm.run_mib < min_run {
            p.push(format!("vm.run_mib: must be ≥ {min_run}"));
        }
        if vm.tmp_mib < min_tmp {
            p.push(format!("vm.tmp_mib: must be ≥ {min_tmp}"));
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
        p.extend(
            port_problems(&net.ports)
                .into_iter()
                .map(|e| format!("network.ports: {e}")),
        );
        for d in &net.dns {
            match d.parse::<std::net::IpAddr>() {
                Err(_) => p.push(format!("network.dns: {d:?} is not an IP address")),
                // The guest's resolv.conf is built from IPv4 nameservers (its only network).
                Ok(std::net::IpAddr::V6(_)) => {
                    p.push(format!("network.dns: {d:?}: the guest network is IPv4-only"));
                }
                Ok(_) => {}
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
            p.extend(duration_problem(
                &format!("snapshot.warmup[{i}].timeout"),
                w.timeout,
            ));
        }
        if snap.warmup_join == Some(true) && self.online_mode() {
            p.push(
                "snapshot.warmup_join: the warmup join is an offline login, which an online-mode \
                 server refuses; remove it (it defaults to off with online-mode = true)"
                    .into(),
            );
        }
        p.extend(duration_problem("snapshot.settle", snap.settle));
        p.extend(max_age_problem("snapshot.max_age", snap.max_age));
        p
    }
}

/// `[server]` without `eula`: the problem names the fix.
pub const EULA_MISSING: &str = "server.eula: missing — Propel never implies the Minecraft EULA; \
     accept it (https://aka.ms/MinecraftEULA) by adding `eula = true` under [server]";
/// `eula = false` in a recipe being built.
pub const EULA_FALSE: &str = "server.eula: must be true — accept the Minecraft EULA \
     (https://aka.ms/MinecraftEULA) by setting `eula = true` under [server]";

/// The `[server] type` string: `<software>@<version>[#<build>]`, e.g. `"paper@26.3"` (the
/// newest stable build) or `"paper@26.3#273"` (a pinned one). The software parses open (an
/// unknown one is a validation problem, named as such); the version is checked by validation.
pub fn parse_server_type(s: &str) -> std::result::Result<(ServerType, String, Build), String> {
    const EG: &str = "e.g. \"paper@26.3\", or \"paper@26.3#273\" to pin a build";
    let Some((software, rest)) = s.split_once('@') else {
        return Err(if ServerType::from(s).is_known() {
            format!("server.type: {s:?} needs a version: type = \"{s}@<version>\" ({EG})")
        } else {
            format!("server.type: {s:?}: expected <software>@<version>[#<build>] ({EG})")
        });
    };
    if software.is_empty() {
        return Err(format!(
            "server.type: {s:?}: the server software is missing ({EG})"
        ));
    }
    let (version, build) = match rest.split_once('#') {
        None => (rest, Build::LatestStable),
        Some((v, b)) => match b.parse::<u32>() {
            Ok(n) if n > 0 && b.bytes().all(|c| c.is_ascii_digit()) => (v, Build::Number(n)),
            _ => {
                return Err(format!(
                    "server.type: {s:?}: the build after '#' must be a number ≥ 1 ({EG})"
                ));
            }
        },
    };
    if version.is_empty() {
        return Err(format!("server.type: {s:?}: the version is missing ({EG})"));
    }
    Ok((ServerType::from(software), version.to_owned(), build))
}

/// The pre-v0.1 `[server]` spellings (`paper = "26.3#273"`, or `type = "paper"` with `version`
/// and `build`), refused with the `type = "…"` that replaces them.
fn legacy_server_keys(server: &toml::Table) -> Option<String> {
    use toml::Value;
    let legacy: Vec<&str> = ["paper", "version", "build"]
        .into_iter()
        .filter(|k| server.contains_key(*k))
        .collect();
    if legacy.is_empty() {
        return None;
    }
    let spec = match (server.get("paper"), server.get("version"), server.get("build")) {
        (Some(Value::String(p)), _, _) => match p.split_once('#') {
            Some((v, b)) => Some(format!("paper@{v}#{b}")),
            None => Some(format!("paper@{p}")),
        },
        (None, Some(Value::String(v)), b) => {
            let software = match server.get("type") {
                Some(Value::String(t)) if !t.contains('@') => t.as_str(),
                _ => "paper",
            };
            match b {
                Some(Value::Integer(n)) => Some(format!("{software}@{v}#{n}")),
                _ => Some(format!("{software}@{v}")),
            }
        }
        _ => None,
    };
    let fix = spec.map_or_else(
        || "type = \"paper@<version>\" (or \"paper@<version>#<build>\")".to_owned(),
        |s| format!("type = \"{s}\""),
    );
    Some(format!(
        "server.{}: no longer supported; the server is one string now: {fix}",
        legacy.join(", server.")
    ))
}

/// One `plugins = [...]` string: `modrinth:<project>@<version>`, or a local `.jar` / directory.
pub fn parse_plugin_shorthand(s: &str) -> std::result::Result<Plugin, String> {
    if let Some(rest) = s.strip_prefix("modrinth:") {
        return match rest.split_once('@') {
            Some((project, version)) if !project.is_empty() && !version.is_empty() => Ok(Plugin::Modrinth {
                project: project.to_owned(),
                version: version.to_owned(),
            }),
            _ => Err(format!(
                "plugin {s:?}: expected modrinth:<project>@<exact version>, e.g. modrinth:luckperms@5.5.71"
            )),
        };
    }
    if s.starts_with("https://") || s.starts_with("http://") {
        return Err(format!(
            "plugin {s:?}: a URL plugin needs its sha256 — use a [[plugins]] table with \
             source = \"url\", url and sha256"
        ));
    }
    if s.trim().is_empty() {
        return Err("plugins: an entry is empty".into());
    }
    if let Some((scheme, _)) = s.split_once(':')
        && scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    {
        return Err(format!(
            "plugin {s:?}: unknown source {scheme:?} (use modrinth:<project>@<version> or a local \
             path; anything else needs a [[plugins]] table)"
        ));
    }
    Ok(Plugin::Path { path: s.to_owned() })
}

/// Rewrites the shorthand spellings in a parsed `propel.toml` into the full schema: `[server]
/// plugins = [...]` and string entries of a top-level `plugins` array; refuses the pre-v0.1
/// server keys ([`legacy_server_keys`]). Returns whether anything changed; `Err` lists every
/// problem.
pub fn expand_shorthand(t: &mut toml::Table) -> std::result::Result<bool, Vec<String>> {
    use toml::Value;
    let mut problems = Vec::new();
    let mut changed = false;
    let mut moved_plugins = None;
    if let Some(Value::Table(server)) = t.get_mut("server") {
        problems.extend(legacy_server_keys(server));
        if let Some(p) = server.remove("plugins") {
            changed = true;
            moved_plugins = Some(p);
        }
    }
    if let Some(p) = moved_plugins {
        if t.contains_key("plugins") {
            problems.push("plugins: given both under [server] and at the top level; keep one".into());
        } else {
            t.insert("plugins".into(), p);
        }
    }
    match t.get_mut("plugins") {
        Some(Value::Array(items)) => {
            for (i, item) in items.iter_mut().enumerate() {
                let Value::String(s) = item else { continue };
                changed = true;
                match parse_plugin_shorthand(s) {
                    Ok(p) => {
                        *item = Value::try_from(&p).expect("plugins serialise to TOML");
                    }
                    Err(e) => problems.push(format!("plugins[{i}]: {e}")),
                }
            }
        }
        Some(_) if changed => problems.push("plugins: must be a list".into()),
        _ => {}
    }
    if problems.is_empty() {
        Ok(changed)
    } else {
        Err(problems)
    }
}

/// Whether `name` is a plugin jar's file name (`*.jar`, any case, not hidden).
pub fn is_plugin_jar_name(name: &str) -> bool {
    !name.starts_with('.')
        && Path::new(name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jar"))
}

/// Expands a `source = "path"` plugin relative to the recipe directory: a `.jar` file yields
/// itself; a directory yields its `*.jar` entries (non-recursive, sorted by file name). Every
/// result is canonical and inside the recipe directory ([`confine`]).
pub fn expand_path_plugin(recipe_dir: &Path, path: &str, origin: Option<&str>) -> Result<Vec<PathBuf>> {
    let what = "plugins path";
    let full = confine(recipe_dir, path, what, origin)?;
    let base = recipe_dir
        .canonicalize()
        .map_err(|e| PropelError::io("resolve", recipe_dir, e))?;
    let is_jar = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_none_or(is_plugin_jar_name)
    };
    let invalid = |msg: String| PropelError::recipe_invalid(origin, msg);
    let meta = std::fs::metadata(&full).map_err(|e| invalid(format!("{what} {path:?}: {e}")))?;
    if meta.is_file() {
        // The name as written: it is the jar's name in plugins/.
        return if is_jar(&full) {
            Ok(vec![recipe_dir.join(path)])
        } else {
            Err(invalid(format!("{what} {path:?}: not a .jar file")))
        };
    }
    let mut jars = Vec::new();
    let dir = recipe_dir.join(path);
    for entry in std::fs::read_dir(&dir).map_err(|e| invalid(format!("{what} {path:?}: {e}")))? {
        let entry = entry.map_err(|e| invalid(format!("{what} {path:?}: {e}")))?;
        let p = entry.path();
        if is_jar(&p) && p.is_file() {
            let canon = p.canonicalize().map_err(|e| PropelError::io("resolve", &p, e))?;
            within(&base, &canon, what, &p.display().to_string(), origin)?;
            // Keep the entry's own name: it is the jar's name in plugins/.
            jars.push(p);
        }
    }
    if jars.is_empty() {
        return Err(invalid(format!(
            "{what} {path:?}: directory contains no .jar files"
        )));
    }
    jars.sort();
    Ok(jars)
}

#[cfg(test)]
pub(crate) mod tests;
