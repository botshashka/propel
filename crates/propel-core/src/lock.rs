//! `propel.lock` — the resolution of a recipe, written next to `propel.toml` by `propel build`
//! and enforced by `--locked` (spec §5.3).
//!
//! TOML, strict, versioned. It records exactly what resolution found, so a [`Resolution`] (and
//! from it the `recipe_hash`) can be rebuilt offline.

use crate::digest::{Digest, Sha256Hex, Sha512Hex};
use crate::recipe::{Build, Plugin, Recipe, ServerSource, ServerType, normalize_dest};
use crate::resolved::{Library, Resolution, ResolvedFile, ResolvedServer};
use crate::{PropelError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const LOCK_VERSION: u32 = 1;
pub const LOCK_FILE: &str = "propel.lock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    pub version: u32,
    pub recipe_hash: Digest,
    pub server: LockedServer,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<LockedPlugin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mods: Vec<LockedPlugin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<LockedFile>,
    /// Velocity's `forwarding_secret_file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<LockedSecret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world: Option<LockedWorld>,
}

/// The server as resolved. A Paper lock reads as in v0.1 plus `vanilla`; the fields a type has
/// no use for are absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedServer {
    #[serde(rename = "type")]
    pub kind: ServerType,
    /// Empty for a custom jar.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<u32>,
    /// Fabric's loader version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// Fabric's installer (the server launcher) version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer: Option<String>,
    /// A custom jar's recipe path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jar: Option<String>,
    /// Where the jar came from (absent for a local `jar`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// Purpur's published md5, checked on download; the sha256 is Propel's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    /// The jar the guest runs (Fabric: the server launcher, as served without a query string).
    pub sha256: Sha256Hex,
    /// The vanilla server jar: seeded into a Paperclip's `cache/`, verified after a Fabric bake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vanilla: Option<LockedVanilla>,
    /// The Maven libraries Fabric's launcher downloads, verified after the bake.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libraries: Vec<Library>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedVanilla {
    pub url: String,
    /// Mojang's own digest (Fabric's launcher checks it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    pub sha256: Sha256Hex,
}

/// Where a Paperclip looks for the vanilla jar it patches (`META-INF/download-context`'s file
/// name under `cache/`).
pub fn paperclip_seed(version: &str) -> String {
    format!("cache/mojang_{version}.jar")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum LockedPlugin {
    Modrinth {
        project: String,
        version: String,
        /// Modrinth's version id (e.g. `"H1x6Z3Fe"`).
        version_id: String,
        url: String,
        /// Modrinth publishes sha1 + sha512 only; sha256 is computed by Propel on download.
        sha512: Sha512Hex,
        dest: String,
        sha256: Sha256Hex,
    },
    Url {
        url: String,
        dest: String,
        sha256: Sha256Hex,
    },
    /// One entry per jar: a recipe directory path expands to several, each recording the
    /// recipe's `path`.
    Path {
        path: String,
        dest: String,
        sha256: Sha256Hex,
    },
}

impl LockedPlugin {
    pub fn dest(&self) -> &str {
        match self {
            LockedPlugin::Modrinth { dest, .. }
            | LockedPlugin::Url { dest, .. }
            | LockedPlugin::Path { dest, .. } => dest,
        }
    }

    pub fn sha256(&self) -> Sha256Hex {
        match self {
            LockedPlugin::Modrinth { sha256, .. }
            | LockedPlugin::Url { sha256, .. }
            | LockedPlugin::Path { sha256, .. } => *sha256,
        }
    }

    /// Whether this entry was resolved from recipe plugin `p`.
    pub fn resolves(&self, p: &Plugin) -> bool {
        match (self, p) {
            (
                LockedPlugin::Modrinth { project, version, .. },
                Plugin::Modrinth {
                    project: rp,
                    version: rv,
                },
            ) => project == rp && version == rv,
            (LockedPlugin::Url { url, .. }, Plugin::Url { url: ru, .. }) => url == ru,
            (LockedPlugin::Path { path, .. }, Plugin::Path { path: rp }) => path == rp,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedFile {
    pub src: String,
    pub dest: String,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedWorld {
    pub path: String,
    pub sha256: Sha256Hex,
}

/// A recipe file by its path and digest (Velocity's forwarding secret).
pub type LockedSecret = LockedWorld;

fn invalid(origin: Option<&str>, msg: String) -> PropelError {
    PropelError::recipe_invalid(Some(origin.unwrap_or(LOCK_FILE)), msg)
}

impl Lock {
    pub fn from_toml(text: &str, origin: Option<&str>) -> Result<Self> {
        // Check the version first so a newer lock gets a clear message instead of a field error.
        let probe: toml::Table = toml::from_str(text).map_err(|e| invalid(origin, e.message().to_owned()))?;
        match probe.get("version").and_then(toml::Value::as_integer) {
            Some(v) if v == i64::from(LOCK_VERSION) => {}
            Some(v) => {
                return Err(invalid(
                    origin,
                    format!("lock version {v} is not supported (this propel writes {LOCK_VERSION})"),
                ));
            }
            None => return Err(invalid(origin, "missing integer `version`".into())),
        }
        toml::from_str(text).map_err(|e| invalid(origin, e.message().to_owned()))
    }

    pub fn to_toml(&self) -> String {
        let body = toml::to_string(self).expect("locks always serialise");
        format!("# Generated by `propel build`. Do not edit; commit it for reproducible builds.\n{body}")
    }

    /// Plugins and files in destination order: the lock's content, independent of how the
    /// recipe orders them.
    pub fn canonicalize(&mut self) {
        self.plugins.sort_by(|a, b| a.dest().cmp(b.dest()));
        self.mods.sort_by(|a, b| a.dest().cmp(b.dest()));
        self.server.libraries.sort();
        self.files.sort_by(|a, b| a.dest.cmp(&b.dest));
    }

    /// A [`Lock::canonicalize`]d copy.
    pub fn canonical(&self) -> Lock {
        let mut l = self.clone();
        l.canonicalize();
        l
    }

    /// The offline [`Resolution`] this lock records for `recipe`. Every entry is matched to the
    /// recipe input it came from (plugins by source, files by destination and source, the world by
    /// path), so a lock for an edited recipe is refused instead of being applied by position.
    pub fn resolution(&self, recipe: &Recipe, origin: Option<&str>) -> Result<Resolution> {
        let stale = |what: String| invalid(origin, format!("lock does not match the recipe: {what}"));
        let server = self.server(recipe).map_err(stale)?;
        for (what, locked, wanted) in [
            ("plugin", &self.plugins, &recipe.plugins),
            ("mod", &self.mods, &recipe.mods),
        ] {
            if let Some(p) = locked.iter().find(|l| !wanted.iter().any(|p| l.resolves(p))) {
                return Err(stale(format!("{what} {} is not in the recipe", p.dest())));
            }
            if let Some(i) = wanted.iter().position(|p| !locked.iter().any(|l| l.resolves(p))) {
                return Err(stale(format!("{what}s[{i}] is not locked")));
            }
        }
        let secret = match (&self.secret, &recipe.server.forwarding_secret_file) {
            (Some(l), Some(r)) if l.path == *r => Some(l.sha256),
            (None, None) => None,
            _ => return Err(stale("server.velocity.forwarding_secret_file differs".into())),
        };
        let mut seeds = Vec::new();
        if let Some(v) = self
            .server
            .vanilla
            .as_ref()
            .filter(|_| recipe.server.kind.paper_family())
            && !recipe.server.is_custom()
        {
            seeds.push(ResolvedFile {
                dest: paperclip_seed(&self.server.version),
                sha256: v.sha256,
            });
        }
        for f in &recipe.server.seed_files {
            seeds.push(ResolvedFile {
                dest: normalize_dest(&f.dest).unwrap_or_else(|| f.dest.clone()),
                sha256: f.sha256,
            });
        }
        let mut locked: BTreeMap<String, &LockedFile> = BTreeMap::new();
        for f in &self.files {
            let dest = normalize_dest(&f.dest).ok_or_else(|| stale(format!("bad file dest {:?}", f.dest)))?;
            locked.insert(dest, f);
        }
        let mut files = Vec::with_capacity(recipe.files.len());
        for (i, rf) in recipe.files.iter().enumerate() {
            let dest = normalize_dest(&rf.dest).unwrap_or_else(|| rf.dest.clone());
            match locked.remove(&dest) {
                Some(l) if l.src == rf.src => files.push(ResolvedFile {
                    dest,
                    sha256: l.sha256,
                }),
                _ => return Err(stale(format!("files[{i}] ({} → {dest}) is not locked", rf.src))),
            }
        }
        if let Some(dest) = locked.keys().next() {
            return Err(stale(format!("file {dest} is not in the recipe")));
        }
        let world = match (&self.world, &recipe.world) {
            (Some(l), Some(r)) if l.path == r.path => Some(l.sha256),
            (None, None) => None,
            _ => return Err(stale("[world] differs".into())),
        };
        let files_of = |l: &[LockedPlugin]| {
            l.iter()
                .map(|p| ResolvedFile {
                    dest: p.dest().to_owned(),
                    sha256: p.sha256(),
                })
                .collect()
        };
        Ok(Resolution {
            server,
            seeds,
            plugins: files_of(&self.plugins),
            mods: files_of(&self.mods),
            secret,
            files,
            world,
        })
    }

    /// The locked server, if it is the one `recipe` asks for.
    fn server(&self, recipe: &Recipe) -> std::result::Result<ResolvedServer, String> {
        let (l, r) = (&self.server, &recipe.server);
        check_server(l, r)?;
        if !r.is_custom() && (r.kind.paper_family() || r.kind == ServerType::Fabric) && l.vanilla.is_none() {
            return Err(format!(
                "server {} has no vanilla jar locked (a lock from before Propel seeded it); run \
                 `propel build` without --locked to update it",
                l.spec()
            ));
        }
        Ok(ResolvedServer {
            kind: l.kind.clone(),
            version: l.version.clone(),
            build: l.build,
            sha256: l.sha256,
            loader: l.loader.clone(),
            installer: l.installer.clone(),
            vanilla: l.vanilla.as_ref().map(|v| v.sha256),
            libraries: l.libraries.clone(),
        })
    }
}

impl LockedServer {
    /// A managed server's jar, nothing else locked yet.
    pub fn managed(
        kind: ServerType,
        version: &str,
        build: Option<u32>,
        url: &str,
        sha256: Sha256Hex,
    ) -> Self {
        LockedServer {
            kind,
            version: version.to_owned(),
            build,
            loader: None,
            installer: None,
            jar: None,
            url: url.to_owned(),
            md5: None,
            sha256,
            vanilla: None,
            libraries: Vec::new(),
        }
    }

    /// How messages name it: `paper@26.3#273`, `fabric@26.3+0.20.1`, `jar server.jar`,
    /// `url https://…`.
    pub fn spec(&self) -> String {
        if let Some(j) = &self.jar {
            return format!("jar {j}");
        }
        if self.version.is_empty() {
            return format!("url {}", self.url);
        }
        let mut s = format!("{}@{}", self.kind, self.version);
        if let Some(b) = self.build {
            s += &format!("#{b}");
        }
        if let Some(x) = &self.loader {
            s += &format!("+{x}");
        }
        s
    }
}

/// Whether locked server `l` is the one recipe server `r` asks for (a pinned build or loader,
/// the installer, a custom jar's path or URL); `Err` says how they differ.
pub fn check_server(l: &LockedServer, r: &crate::recipe::Server) -> std::result::Result<(), String> {
    let wanted = match &r.source {
        ServerSource::Jar(j) => format!("jar {j}"),
        ServerSource::Url(u) => format!("url {u}"),
        ServerSource::Managed { .. } => r.type_spec(),
    };
    let matches = l.kind == r.kind
        && match &r.source {
            ServerSource::Managed { version, build } => {
                l.jar.is_none()
                    && l.version == *version
                    && match build {
                        Build::LatestStable => true,
                        Build::Number(n) => l.build == Some(*n),
                        Build::Loader(x) => l.loader.as_deref() == Some(x),
                    }
                    && (r.installer.is_none() || r.installer == l.installer)
            }
            ServerSource::Jar(j) => l.jar.as_deref() == Some(j),
            ServerSource::Url(u) => l.jar.is_none() && l.version.is_empty() && l.url == *u,
        };
    if matches {
        Ok(())
    } else {
        Err(format!(
            "server {} is locked, the recipe asks for {wanted}",
            l.spec()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::Recipe;
    use crate::resolved::ResolvedRecipe;

    const H1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn lock_text(recipe_hash: &str) -> String {
        format!(
            r#"version = 1
recipe_hash = "{recipe_hash}"

[server]
type = "paper"
version = "26.3"
build = 273
url = "https://fill-data.papermc.io/v1/objects/2279e4e0/paper-26.3-273.jar"
sha256 = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364"

[server.vanilla]
url = "https://piston-data.mojang.com/v1/objects/33680f5f2ac32864d6d7cf5e56a705fdb3e05f4c/server.jar"
sha256 = "d052f14d7a173734fba553711e5b570162e2f2a313267ee31a21b975a679be64"

[[plugins]]
source = "modrinth"
project = "luckperms"
version = "5.5.71"
version_id = "H1x6Z3Fe"
url = "https://cdn.modrinth.com/data/Vebnzrzj/versions/H1x6Z3Fe/LuckPerms-Bukkit-5.5.71.jar"
sha512 = "{sha512}"
dest = "plugins/LuckPerms-Bukkit-5.5.71.jar"
sha256 = "{H1}"

[[plugins]]
source = "path"
path = "build/libs/my-plugin.jar"
dest = "plugins/my-plugin.jar"
sha256 = "{H2}"

[[files]]
src = "test/LuckPerms/config.yml"
dest = "plugins/LuckPerms/config.yml"
sha256 = "{H1}"
"#,
            sha512 = "ab".repeat(64)
        )
    }

    #[test]
    fn round_trips_through_toml() {
        let text = lock_text(&format!("sha256:{H1}"));
        let lock = Lock::from_toml(&text, None).unwrap();
        assert_eq!(lock.plugins.len(), 2);
        assert_eq!(lock.plugins[0].dest(), "plugins/LuckPerms-Bukkit-5.5.71.jar");
        let out = lock.to_toml();
        assert!(out.starts_with("# Generated by `propel build`"));
        assert_eq!(Lock::from_toml(&out, None).unwrap(), lock);
    }

    #[test]
    fn resolution_rebuilds_the_recipe_hash_offline() {
        let recipe = Recipe::from_toml(
            r#"schema = 1
[server]
type = "paper@26.3"
eula = true
[[plugins]]
source = "modrinth"
project = "luckperms"
version = "5.5.71"
[[plugins]]
source = "path"
path = "build/libs/my-plugin.jar"
[[files]]
src = "test/LuckPerms/config.yml"
dest = "plugins/LuckPerms/config.yml"
"#,
            None,
        )
        .unwrap();
        let lock = Lock::from_toml(&lock_text(&format!("sha256:{H1}")), None).unwrap();
        let res = lock.resolution(&recipe, None).unwrap();
        assert_eq!(res.server.build, Some(273));
        assert_eq!(res.seeds.len(), 1);
        assert_eq!(res.seeds[0].dest, "cache/mojang_26.3.jar");
        assert_eq!(res.files.len(), 1);
        assert!(res.world.is_none());
        let resolved = ResolvedRecipe::new(&recipe, &res).unwrap();
        // The same lock always reproduces the same hash.
        assert_eq!(
            resolved.recipe_hash(),
            ResolvedRecipe::new(&recipe, &lock.resolution(&recipe, None).unwrap())
                .unwrap()
                .recipe_hash()
        );
    }

    fn recipe_with(extra: &str) -> Recipe {
        Recipe::from_toml(
            &format!(
                r#"schema = 1
[server]
type = "paper@26.3"
eula = true
{extra}"#
            ),
            None,
        )
        .unwrap()
    }

    const PLUGINS: &str = r#"[[plugins]]
source = "modrinth"
project = "luckperms"
version = "5.5.71"
[[plugins]]
source = "path"
path = "build/libs/my-plugin.jar"
"#;
    const FILE: &str = r#"[[files]]
src = "test/LuckPerms/config.yml"
dest = "./plugins/LuckPerms/config.yml"
"#;

    #[test]
    fn a_lock_for_another_recipe_is_refused() {
        let lock = Lock::from_toml(&lock_text(&format!("sha256:{H1}")), Some("p.lock")).unwrap();
        // Spelling the dest differently still matches.
        lock.resolution(&recipe_with(&format!("{FILE}{PLUGINS}")), None)
            .unwrap();
        let cases = [
            (
                recipe_with(FILE),
                "plugin plugins/LuckPerms-Bukkit-5.5.71.jar is not in the recipe",
            ),
            (
                recipe_with(&format!(
                    "{FILE}{PLUGINS}[[plugins]]\nsource = \"url\"\nurl = \"https://example.org/x.jar\"\nsha256 = \"{H1}\"\n"
                )),
                "plugins[2] is not locked",
            ),
            (
                recipe_with(PLUGINS),
                "file plugins/LuckPerms/config.yml is not in the recipe",
            ),
            (
                recipe_with(&format!("{PLUGINS}{}", FILE.replace("test/", "other/"))),
                "files[0] (other/LuckPerms/config.yml → plugins/LuckPerms/config.yml) is not locked",
            ),
            (
                recipe_with(&format!("{FILE}{PLUGINS}[world]\npath = \"w\"\n")),
                "[world] differs",
            ),
            (
                Recipe::from_toml(
                    &recipe_with(&format!("{FILE}{PLUGINS}"))
                        .to_toml()
                        .replace("26.3", "26.4"),
                    None,
                )
                .unwrap(),
                "server paper@26.3#273 is locked, the recipe asks for paper@26.4",
            ),
        ];
        for (recipe, needle) in cases {
            let e = lock.resolution(&recipe, Some("p.lock")).unwrap_err();
            assert!(e.to_string().contains(needle), "{needle}: {e}");
            assert!(e.to_string().contains("lock does not match the recipe"), "{e}");
        }
        let mut bad = lock.clone();
        bad.files[0].dest = "../x".into();
        let e = bad
            .resolution(&recipe_with(&format!("{FILE}{PLUGINS}")), None)
            .unwrap_err();
        assert!(e.to_string().contains("bad file dest"), "{e}");
    }

    #[test]
    fn world_and_url_entries_round_trip() {
        let mut lock = Lock::from_toml(&lock_text(&format!("sha256:{H1}")), None).unwrap();
        lock.world = Some(LockedWorld {
            path: "fixtures/world".into(),
            sha256: H2.parse().unwrap(),
        });
        lock.plugins.push(LockedPlugin::Url {
            url: "https://example.org/Foo-1.2.jar".into(),
            dest: "plugins/Foo-1.2.jar".into(),
            sha256: H1.parse().unwrap(),
        });
        let back = Lock::from_toml(&lock.to_toml(), None).unwrap();
        assert_eq!(back, lock);
        let recipe = recipe_with(&format!(
            "{FILE}{PLUGINS}[[plugins]]\nsource = \"url\"\nurl = \"https://example.org/Foo-1.2.jar\"\nsha256 = \"{H1}\"\n[world]\npath = \"fixtures/world\"\n"
        ));
        assert_eq!(
            back.resolution(&recipe, None).unwrap().world,
            Some(H2.parse().unwrap())
        );
        assert_eq!(back.plugins[2].sha256().to_string(), H1);
    }

    #[test]
    fn rejects_bad_locks() {
        let good = lock_text(&format!("sha256:{H1}"));
        let cases = [
            ("not toml = = 1".to_owned(), "expected"),
            (good.replace("version = 1\n", ""), "missing integer `version`"),
            (
                good.replace("version = 1\n", "version = 2\n"),
                "lock version 2 is not supported",
            ),
            (good.replace(&format!("sha256:{H1}"), H1), "sha256:"),
            (
                good.replace(
                    "dest = \"plugins/my-plugin.jar\"",
                    "dest = \"plugins/my-plugin.jar\"\nextra = 1",
                ),
                "unknown field",
            ),
            (good.replace(&"ab".repeat(64), "AB"), "128 lowercase hex"),
        ];
        for (text, needle) in cases {
            let e = Lock::from_toml(&text, Some("x/propel.lock")).unwrap_err();
            assert!(e.to_string().contains(needle), "{needle}: {e}");
            assert!(e.to_string().contains("x/propel.lock"));
        }
        let e = Lock::from_toml("version = 9", None).unwrap_err();
        assert!(e.to_string().contains("invalid recipe propel.lock"), "{e}");
    }
}
