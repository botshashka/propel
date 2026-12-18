//! Pinned server builds the store already has, so they resolve with no network access.
//!
//! A build named by its number (Paper, Folia, Velocity, Purpur `#<build>`) or a Fabric game with
//! its `+<loader>` and `installer` never changes. Once one has been resolved from its API and its
//! jar verified, its [`LockedServer`] is recorded under `blobs/servers/<key>`; the next resolve of
//! that build reads it instead of asking the API or downloading anything, and produces the same
//! lock. A recipe that doesn't pin the build (`latest`) still asks the API which build is current,
//! and then finds that build here ([`Resolver::purpur`], [`Resolver::fabric`]).
//!
//! - **Keys** are the build's parts joined by `+` (`purpur+26.2+2618`,
//!   `fabric+26.3+0.20.1+1.1.2`): versions are `[A-Za-z0-9._-]` only, so a key names one build.
//! - **Entries are hints**, as the sha512 index's are: one that is unreadable, names another
//!   build (a case-insensitive file system folding two keys), points at another endpoint, or
//!   whose jar is no longer in the store counts for nothing, and the API is asked.
//! - **Only a verified resolution is recorded** (the API's build, its jar checked against what
//!   the API published), never a lock file's or a recipe's word: one client's recipe can't make
//!   another's build resolve to a different jar.
//! - **A recipe's `server.sha256`** must match the recorded build, as it must match the API's.
//!   Without an entry, a Purpur build whose pinned jar is in the store resolves from the pin
//!   (Purpur's download URL is the build's, and the md5 it publishes is the jar's own, read from
//!   the blob, which must still hash to the pin); the other types need the entry, as their lock
//!   records what only the API says (Fill's download URL, Fabric's libraries).
//! - **A jar in the store is trusted as published** (verified on download, written once,
//!   read-only), as a lock's jar is: an entry doesn't rehash it.

use super::{Resolver, fabric, purpur};
use crate::digest::Sha256Hex;
use crate::lock::LockedServer;
use crate::recipe::{Build, Server, ServerSource, ServerType};
use crate::store::Store;
use std::path::PathBuf;

/// The key of a fully pinned build: its type, version and build number, or Fabric's game,
/// loader and installer. `None` for anything else (a custom jar, an unpinned or invalid spec).
pub fn key(
    kind: &ServerType,
    version: &str,
    build: Option<u32>,
    loader: Option<&str>,
    installer: Option<&str>,
) -> Option<String> {
    let ok = |v: &str| crate::recipe::valid_paper_version(v);
    if !kind.managed() || !ok(version) {
        return None;
    }
    match (kind, build, loader, installer) {
        (ServerType::Fabric, None, Some(l), Some(i)) if ok(l) && ok(i) => {
            Some(format!("{kind}+{version}+{l}+{i}"))
        }
        (ServerType::Fabric, ..) => None,
        (_, Some(n), None, None) => Some(format!("{kind}+{version}+{n}")),
        _ => None,
    }
}

/// The key of what recipe server `s` pins, if it pins a whole build.
pub fn key_for(s: &Server) -> Option<String> {
    let ServerSource::Managed { version, build } = &s.source else {
        return None;
    };
    match build {
        Build::Number(n) => key(&s.kind, version, Some(*n), None, None),
        Build::Loader(l) => key(&s.kind, version, None, Some(l), s.installer.as_deref()),
        Build::LatestStable => None,
    }
}

/// The key a resolved server is recorded under.
pub fn key_of(l: &LockedServer) -> Option<String> {
    if l.jar.is_some() {
        return None;
    }
    key(
        &l.kind,
        &l.version,
        l.build,
        l.loader.as_deref(),
        l.installer.as_deref(),
    )
}

fn path(store: &Store, key: &str) -> PathBuf {
    store.servers_index_dir().join(key)
}

/// The recorded build `key`, while its jar is in the store.
pub fn lookup(store: &Store, key: &str) -> Option<LockedServer> {
    let bytes = std::fs::read(path(store, key)).ok()?;
    let l: LockedServer = serde_json::from_slice(&bytes).ok()?;
    (key_of(&l).as_deref() == Some(key) && store.blob(&l.sha256).is_file()).then_some(l)
}

/// The jar a recorded build names, if the entry at `path` is one ([`crate::snapshots::prune`]
/// removes it with that blob, and any entry that isn't one).
pub fn entry_blob(path: &std::path::Path) -> Option<Sha256Hex> {
    let bytes = std::fs::read(path).ok()?;
    let l: LockedServer = serde_json::from_slice(&bytes).ok()?;
    let name = path.file_name()?.to_str()?;
    (key_of(&l).as_deref() == Some(name)).then_some(l.sha256)
}

/// Records `l`, a build just resolved from its API with its jar verified in the store. Best
/// effort, as the sha512 index: without it the build is only asked for again.
pub fn record(store: &Store, l: &LockedServer) {
    let Some(key) = key_of(l) else { return };
    if lookup(store, &key).as_ref() == Some(l) {
        return;
    }
    let json = serde_json::to_vec_pretty(l).expect("a lock serializes");
    let p = path(store, &key);
    if let Err(e) = crate::fsx::write_atomic(&p, &json, 0o644) {
        crate::logln!("propel: {} was not recorded: {e}", p.display());
    }
}

/// The md5 of blob `pin` (lowercase hex), read whole: `None` when it is absent or its bytes no
/// longer hash to its name (the API path then downloads it again, replacing it).
fn pinned_md5(store: &Store, pin: &Sha256Hex) -> Option<String> {
    use sha2::Digest as _;
    use std::io::Read as _;
    let mut f = std::fs::File::open(store.blob(pin)).ok()?;
    let (mut m5, mut s256) = (md5::Md5::new(), sha2::Sha256::new());
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match f.read(&mut buf).ok()? {
            0 => break,
            n => {
                m5.update(&buf[..n]);
                s256.update(&buf[..n]);
            }
        }
    }
    (Sha256Hex(s256.finalize().into()) == *pin).then(|| hex::encode(m5.finalize()))
}

impl Resolver<'_> {
    /// Whether recorded build `l` is the one this resolver's endpoints would lock: the URLs it
    /// derives (Purpur's download, Fabric's launcher) are those of the API it asks.
    pub(super) fn derives(&self, l: &LockedServer) -> bool {
        match (&l.kind, l.build, &l.loader, &l.installer) {
            (ServerType::Purpur, Some(n), ..) => {
                l.url == purpur::download_url(&self.endpoints.purpur, &l.version, n)
            }
            (ServerType::Fabric, None, Some(loader), Some(installer)) => {
                l.url == fabric::launcher_url(&self.endpoints.fabric_meta, &l.version, loader, installer)
            }
            _ => true,
        }
    }

    /// Recorded build `key`, when it is in the store and this resolver's.
    pub(super) fn recorded(&self, key: &str) -> Option<LockedServer> {
        lookup(self.store, key).filter(|l| self.derives(l))
    }

    /// The build recipe server `s` pins, from the store: its recorded entry, or a Purpur build
    /// from its `server.sha256` pin. `None` when the API must be asked.
    pub(super) fn known(&self, s: &Server) -> Option<LockedServer> {
        let key = key_for(s)?;
        if let Some(l) = self.recorded(&key) {
            return Some(l);
        }
        let (ServerType::Purpur, Some(pin), Some(Build::Number(n))) = (&s.kind, s.sha256, s.build()) else {
            return None;
        };
        let version = s.version()?;
        Some(LockedServer {
            kind: ServerType::Purpur,
            version: version.to_owned(),
            build: Some(*n),
            loader: None,
            installer: None,
            jar: None,
            url: purpur::download_url(&self.endpoints.purpur, version, *n),
            md5: Some(pinned_md5(self.store, &pin)?),
            sha256: pin,
            vanilla: None,
            libraries: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(kind: ServerType, version: &str) -> LockedServer {
        LockedServer {
            kind,
            version: version.into(),
            build: None,
            loader: None,
            installer: None,
            jar: None,
            url: String::new(),
            md5: None,
            sha256: Sha256Hex::of(b"jar"),
            vanilla: None,
            libraries: Vec::new(),
        }
    }

    #[test]
    fn keys_name_whole_builds_only() {
        let k = |kind, v, b, l, i| key(&kind, v, b, l, i);
        assert_eq!(
            k(ServerType::Purpur, "26.2", Some(2618), None, None).as_deref(),
            Some("purpur+26.2+2618")
        );
        assert_eq!(
            k(ServerType::Paper, "1.21.11-rc3", Some(5), None, None).as_deref(),
            Some("paper+1.21.11-rc3+5")
        );
        assert_eq!(
            k(ServerType::Fabric, "26.3", None, Some("0.20.1"), Some("1.1.2")).as_deref(),
            Some("fabric+26.3+0.20.1+1.1.2")
        );
        // Not a whole build: no build, Fabric without its installer, an unsafe part.
        assert_eq!(k(ServerType::Paper, "26.3", None, None, None), None);
        assert_eq!(k(ServerType::Fabric, "26.3", None, Some("0.20.1"), None), None);
        assert_eq!(k(ServerType::Fabric, "26.3", Some(1), None, None), None);
        assert_eq!(k(ServerType::Paper, "26/3", Some(1), None, None), None);
        assert_eq!(k(ServerType::Fabric, "26.3", None, Some("a/b"), Some("1")), None);
        assert_eq!(k(ServerType::Other("x".into()), "1", Some(1), None, None), None);
        assert_eq!(k(ServerType::Vanilla, "1", Some(1), None, None), None);
        assert_eq!(k(ServerType::Paper, "26.3", Some(1), Some("x"), None), None);
        // A custom jar is never a build.
        let mut l = server(ServerType::Paper, "26.3");
        l.build = Some(1);
        assert_eq!(key_of(&l).as_deref(), Some("paper+26.3+1"));
        l.jar = Some("fork.jar".into());
        assert_eq!(key_of(&l), None);
    }

    #[test]
    fn an_entry_is_a_hint_its_jar_and_name_must_back() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        let mut l = server(ServerType::Paper, "26.3");
        l.build = Some(7);
        // No jar: not recorded as found, and the entry counts for nothing.
        record(&store, &l);
        assert_eq!(lookup(&store, "paper+26.3+7"), None);
        store
            .ingest(&b"jar"[..], &crate::store::Check::default())
            .unwrap();
        assert_eq!(lookup(&store, "paper+26.3+7"), Some(l.clone()));
        assert_eq!(entry_blob(&path(&store, "paper+26.3+7")), Some(l.sha256));
        // An entry under another build's key, or unreadable, is nothing.
        std::fs::copy(path(&store, "paper+26.3+7"), path(&store, "paper+26.3+8")).unwrap();
        assert_eq!(lookup(&store, "paper+26.3+8"), None);
        assert_eq!(entry_blob(&path(&store, "paper+26.3+8")), None);
        std::fs::write(path(&store, "paper+26.3+9"), b"torn").unwrap();
        assert_eq!(lookup(&store, "paper+26.3+9"), None);
        assert_eq!(entry_blob(&path(&store, "paper+26.3+9")), None);
        // A custom jar is never recorded.
        let mut jar = l.clone();
        jar.jar = Some("fork.jar".into());
        record(&store, &jar);
        assert_eq!(std::fs::read_dir(store.servers_index_dir()).unwrap().count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn an_index_that_cannot_be_written_is_only_logged() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        std::fs::create_dir_all(store.home.join("blobs")).unwrap();
        std::fs::write(store.servers_index_dir(), b"in the way").unwrap();
        let mut l = server(ServerType::Purpur, "26.2");
        l.build = Some(1);
        record(&store, &l);
        assert_eq!(lookup(&store, "purpur+26.2+1"), None);
    }
}
