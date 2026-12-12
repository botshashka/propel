//! Modrinth v2 (`https://api.modrinth.com/v2`): a project's server-plugin versions and their jar.
//!
//! `GET /project/{id|slug}/version?loaders=[…server loaders…]` lists versions newest first. A
//! file carries `hashes.sha1` and `hashes.sha512` — never sha256, which Propel computes on
//! download. Version numbers are the author's: LuckPerms publishes `v5.5.71-bukkit`, so a recipe's
//! `version = "5.5.71"` matches by exact `version_number` or id first, then with a leading `v` and
//! a `-<loader>`/`+<loader>` suffix ignored. An unknown project is a 404 with an empty body. The
//! golden tests parse a response captured from the live API.

use serde::Deserialize;

pub const BASE: &str = "https://api.modrinth.com/v2";
/// Loaders whose plugins run on Paper.
pub const SERVER_LOADERS: [&str; 5] = ["paper", "bukkit", "spigot", "folia", "purpur"];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Version {
    pub id: String,
    pub project_id: String,
    pub version_number: String,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default)]
    pub game_versions: Vec<String>,
    pub files: Vec<File>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct File {
    pub url: String,
    pub filename: String,
    #[serde(default)]
    pub primary: bool,
    pub size: u64,
    pub hashes: Hashes,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Hashes {
    pub sha512: Option<String>,
    pub sha1: Option<String>,
}

/// The jar a recipe's `{project, version}` resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    pub version_id: String,
    pub version_number: String,
    pub url: String,
    pub filename: String,
    pub size: u64,
    pub sha512: crate::digest::Sha512Hex,
}

/// Project ids and slugs are interpolated into URLs.
pub fn valid_project(p: &str) -> bool {
    !p.is_empty() && p.len() <= 64 && p.chars().all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
}

/// Loaders whose plugins Folia may run (each jar is checked for `folia-supported` too).
pub const FOLIA_LOADERS: [&str; 1] = ["folia"];
/// Velocity's plugins.
pub const VELOCITY_LOADERS: [&str; 1] = ["velocity"];
/// Fabric's mods (filtered by game version too).
pub const FABRIC_LOADERS: [&str; 1] = ["fabric"];

/// The Paper-family plugin versions of `project`.
pub fn versions_url(base: &str, project: &str) -> String {
    versions_url_for(base, project, &SERVER_LOADERS, &[])
}

/// The versions of `project` for one of `loaders` (and, when given, one of `game_versions`).
pub fn versions_url_for(base: &str, project: &str, loaders: &[&str], game_versions: &[&str]) -> String {
    let list = |xs: &[&str]| {
        xs.iter()
            .map(|l| format!("%22{l}%22"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut url = format!("{base}/project/{project}/version?loaders=%5B{}%5D", list(loaders));
    if !game_versions.is_empty() {
        url += &format!("&game_versions=%5B{}%5D", list(game_versions));
    }
    url
}

pub fn parse_versions(body: &[u8]) -> Result<Vec<Version>, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Modrinth versions response: {e}"))
}

/// `5.5.71`, `v5.5.71`, `v5.5.71-bukkit` and `5.5.71+paper` all normalise to `5.5.71` (the
/// suffix only when it names one of the version's own loaders).
fn normalise(n: &str, loaders: &[String]) -> String {
    let n = n.strip_prefix(['v', 'V']).unwrap_or(n);
    for l in loaders {
        for sep in ['-', '+'] {
            if let Some(base) = n.strip_suffix(&format!("{sep}{l}")) {
                return base.to_owned();
            }
        }
    }
    n.to_owned()
}

/// Picks the version a recipe names and its primary jar.
pub fn pick(versions: &[Version], project: &str, want: &str) -> Result<Picked, String> {
    pick_for(versions, project, want, "Paper/Bukkit")
}

/// [`pick`], naming the kind of version (`Velocity`, `Fabric 26.3`) when there is none.
pub fn pick_for(versions: &[Version], project: &str, want: &str, kind: &str) -> Result<Picked, String> {
    let exact: Vec<&Version> = versions
        .iter()
        .filter(|v| v.version_number == want || v.id == want)
        .collect();
    let candidates = if exact.is_empty() {
        // Each side loses the suffix of *this* version's loaders: `5.5.71-bukkit` asks for the
        // same thing as `5.5.71` from a version whose loaders include bukkit.
        versions
            .iter()
            .filter(|v| normalise(&v.version_number, &v.loaders) == normalise(want, &v.loaders))
            .collect()
    } else {
        exact
    };
    let v = match candidates.as_slice() {
        [v] => *v,
        [] => {
            let near: Vec<&str> = versions
                .iter()
                .take(5)
                .map(|v| v.version_number.as_str())
                .collect();
            return Err(format!(
                "modrinth: {project} has no {kind} version {want:?} (newest: {})",
                if near.is_empty() {
                    "none".to_owned()
                } else {
                    near.join(", ")
                }
            ));
        }
        many => {
            let ids: Vec<String> = many
                .iter()
                .map(|v| format!("{} ({})", v.version_number, v.id))
                .collect();
            return Err(format!(
                "modrinth: {project} version {want:?} is ambiguous: {}; use the exact version number or id",
                ids.join(", ")
            ));
        }
    };
    let file = match v.files.iter().find(|f| f.primary) {
        Some(f) => f,
        None if v.files.len() == 1 => &v.files[0],
        None => {
            return Err(format!(
                "modrinth: {project} {} has {} files and none is primary",
                v.version_number,
                v.files.len()
            ));
        }
    };
    if !file.filename.ends_with(".jar") || file.filename.contains('/') || file.filename.starts_with('.') {
        return Err(format!(
            "modrinth: {project} {}: primary file {:?} is not a plugin jar",
            v.version_number, file.filename
        ));
    }
    let sha512 = file
        .hashes
        .sha512
        .as_deref()
        .ok_or_else(|| format!("modrinth: {project} {}: the file has no sha512", v.version_number))?
        .parse()
        .map_err(|e| format!("modrinth: {project} {}: sha512: {e}", v.version_number))?;
    Ok(Picked {
        version_id: v.id.clone(),
        version_number: v.version_number.clone(),
        url: file.url.clone(),
        filename: file.filename.clone(),
        size: file.size,
        sha512,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden() -> Vec<Version> {
        golden_of("luckperms-versions-server.json")
    }

    fn golden_of(file: &str) -> Vec<Version> {
        let p = format!("{}/tests/golden/modrinth/{file}", env!("CARGO_MANIFEST_DIR"));
        parse_versions(&std::fs::read(p).unwrap()).unwrap()
    }

    #[test]
    fn parses_real_modrinth_velocity_response_shape() {
        // `GET /project/luckperms/version?loaders=["velocity"]`, captured verbatim.
        let vs = golden_of("luckperms-versions-velocity.json");
        assert_eq!(vs.len(), 6);
        assert!(vs.iter().all(|v| v.loaders == ["velocity"]));
        assert_eq!(vs[1].version_number, "v5.5.71-velocity");
        for want in ["5.5.71", "v5.5.71", "v5.5.71-velocity", "tamnmXad"] {
            let p = pick_for(&vs, "luckperms", want, "Velocity").unwrap();
            assert_eq!(p.version_id, "tamnmXad", "{want}");
            assert_eq!(p.filename, "LuckPerms-Velocity-5.5.71.jar");
            assert_eq!(
                p.url,
                "https://cdn.modrinth.com/data/Vebnzrzj/versions/tamnmXad/LuckPerms-Velocity-5.5.71.jar"
            );
        }
        // A Bukkit suffix is not one of these versions' loaders.
        let e = pick_for(&vs, "luckperms", "v5.5.71-bukkit", "Velocity").unwrap_err();
        assert!(
            e.contains("no Velocity version \"v5.5.71-bukkit\" (newest: v5.5.95-velocity"),
            "{e}"
        );
    }

    #[test]
    fn parses_real_modrinth_fabric_response_shape() {
        // `GET /project/lithium/version?loaders=["fabric"]&game_versions=["26.3"]`: versions
        // name their game version, and the loader suffix is one of several loaders.
        let vs = golden_of("lithium-versions-fabric-26.3.json");
        assert!(vs.iter().all(|v| v.loaders.iter().any(|l| l == "fabric")));
        assert!(vs.iter().all(|v| v.game_versions.iter().any(|g| g == "26.3")));
        let p = pick_for(&vs, "lithium", "mc26.3-0.26.5", "Fabric 26.3").unwrap();
        assert_eq!(
            (p.version_id.as_str(), p.version_number.as_str()),
            ("rdd6X1L9", "mc26.3-0.26.5-fabric")
        );
        assert_eq!(p.filename, "lithium-fabric-0.26.5+mc26.3.jar");
        assert_eq!(
            pick_for(&vs, "lithium", "mc26.3-0.26.5-fabric", "Fabric 26.3")
                .unwrap()
                .version_id,
            "rdd6X1L9"
        );
        // One version number across game versions (why a lock records the game version).
        let vs = golden_of("ferrite-core-versions-fabric-26.3.json");
        assert_eq!(vs.len(), 1);
        assert!(vs[0].game_versions.len() > 1);
        let p = pick_for(&vs, "ferrite-core", "9.0.0", "Fabric 26.3").unwrap();
        assert_eq!(p.filename, "ferritecore-9.0.0-fabric.jar");
        assert!(p.size > 0);
    }

    #[test]
    fn parses_real_modrinth_version_response() {
        let vs = golden();
        assert_eq!(vs.len(), 5);
        let v = &vs[0];
        assert_eq!(
            (v.id.as_str(), v.version_number.as_str()),
            ("b0mk8uS6", "v5.5.71-bukkit")
        );
        assert!(v.loaders.iter().any(|l| l == "paper"));
        assert!(v.game_versions.iter().any(|g| g == "26.3"));
        // Modrinth publishes sha1 + sha512 only.
        let f = &v.files[0];
        assert!(f.hashes.sha512.is_some() && f.hashes.sha1.is_some());
        let p = pick(&vs, "luckperms", "5.5.71").unwrap();
        assert_eq!(p.version_id, "b0mk8uS6");
        assert_eq!(p.filename, "LuckPerms-Bukkit-5.5.71.jar");
        assert_eq!(
            p.url,
            "https://cdn.modrinth.com/data/Vebnzrzj/versions/b0mk8uS6/LuckPerms-Bukkit-5.5.71.jar"
        );
        assert!(p.size > 1_000_000);
        assert_eq!(p.sha512.to_string(), *f.hashes.sha512.as_ref().unwrap());
    }

    #[test]
    fn versions_match_exactly_by_id_or_normalised() {
        let vs = golden();
        for want in ["5.5.71", "v5.5.71", "v5.5.71-bukkit", "b0mk8uS6"] {
            assert_eq!(
                pick(&vs, "luckperms", want).unwrap().version_id,
                "b0mk8uS6",
                "{want}"
            );
        }
        assert_eq!(
            pick(&vs, "luckperms", "5.5.53").unwrap().version_number,
            "v5.5.53-bukkit"
        );
        let e = pick(&vs, "luckperms", "5.5.7").unwrap_err();
        assert!(
            e.contains("no Paper/Bukkit version \"5.5.7\"") && e.contains("v5.5.71-bukkit"),
            "{e}"
        );
        let e = pick(&[], "x", "1").unwrap_err();
        assert!(e.contains("newest: none"), "{e}");
        // A suffix that is not one of the version's loaders is part of the number.
        let mut odd = vs[0].clone();
        odd.version_number = "5.5.71-beta".into();
        assert!(pick(&[odd], "luckperms", "5.5.71").is_err());
    }

    #[test]
    fn edge_cases_in_versions_and_files() {
        let vs = golden();
        let mut twin = vs[0].clone();
        twin.id = "zzzzzzzz".into();
        twin.version_number = "5.5.71+paper".into();
        let e = pick(&[vs[0].clone(), twin], "luckperms", "5.5.71").unwrap_err();
        assert!(e.contains("ambiguous") && e.contains("zzzzzzzz"), "{e}");

        let mut v = vs[0].clone();
        let mut extra = v.files[0].clone();
        extra.primary = false;
        v.files[0].primary = false;
        v.files.push(extra);
        assert!(
            pick(&[v.clone()], "lp", "5.5.71")
                .unwrap_err()
                .contains("none is primary")
        );
        v.files.truncate(1);
        assert_eq!(
            pick(&[v.clone()], "lp", "5.5.71").unwrap().filename,
            "LuckPerms-Bukkit-5.5.71.jar"
        );
        for bad in ["LuckPerms.zip", "a/b.jar", ".hidden.jar"] {
            let mut b = v.clone();
            b.files[0].filename = bad.into();
            assert!(
                pick(&[b], "lp", "5.5.71")
                    .unwrap_err()
                    .contains("not a plugin jar"),
                "{bad}"
            );
        }
        let mut b = v.clone();
        b.files[0].hashes.sha512 = None;
        assert!(pick(&[b], "lp", "5.5.71").unwrap_err().contains("no sha512"));
        let mut b = v.clone();
        b.files[0].hashes.sha512 = Some("zz".into());
        assert!(pick(&[b], "lp", "5.5.71").unwrap_err().contains("sha512"));
        assert!(parse_versions(b"{}").unwrap_err().contains("unexpected Modrinth"));
        assert_eq!(
            versions_url(BASE, "luckperms"),
            "https://api.modrinth.com/v2/project/luckperms/version?loaders=%5B%22paper%22,%22bukkit%22,%22spigot%22,%22folia%22,%22purpur%22%5D"
        );
        assert!(valid_project("luckperms") && valid_project("Vebnzrzj") && valid_project("a_b-c"));
        assert!(
            !valid_project("")
                && !valid_project("a/b")
                && !valid_project("a?b")
                && !valid_project(&"x".repeat(65))
        );
    }

    #[test]
    fn loader_and_game_version_filters() {
        assert_eq!(
            versions_url_for(BASE, "ferrite-core", &FABRIC_LOADERS, &["26.3"]),
            "https://api.modrinth.com/v2/project/ferrite-core/version?loaders=%5B%22fabric%22%5D&game_versions=%5B%2226.3%22%5D"
        );
        assert_eq!(
            versions_url_for(BASE, "luckperms", &VELOCITY_LOADERS, &[]),
            "https://api.modrinth.com/v2/project/luckperms/version?loaders=%5B%22velocity%22%5D"
        );
        let e = pick_for(&[], "x", "1", "Velocity").unwrap_err();
        assert!(
            e.contains("x has no Velocity version \"1\" (newest: none)"),
            "{e}"
        );
    }
}
