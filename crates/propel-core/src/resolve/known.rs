//! Pinned server builds the store already has, so they resolve with no network access.
//!
//! A build named by its number (Paper, Folia, Velocity, Purpur `#<build>`) or a Fabric game with
//! its `+<loader>` and `installer` never changes. Once one has been resolved from its API and its
//! jar is in the store, its [`LockedServer`] is recorded under `blobs/servers/<key>`; the next
//! resolve of that build reads it instead of asking the API or downloading anything, and
//! produces the same lock. A recipe that doesn't pin the build (`latest`) still asks the API which
//! build is current, then finds that build here (`Resolver::purpur`, `Resolver::fabric`).
//!
//! - **Keys** are the build's parts joined by `+` (`purpur+26.2+2618`,
//!   `fabric+26.3+0.20.1+1.1.2`): versions are `[A-Za-z0-9._-]` only, so a key names one build.
//! - **Entries are hints**, as the sha512 index's are: one that is unreadable, names another
//!   build (a case-insensitive file system folding two keys), was resolved through another API
//!   endpoint, was written under another [`FORMAT`], or whose jar is no longer in the store
//!   counts for nothing, and the API is asked (and the entry rewritten).
//! - **Only the API's resolution is recorded**, its jar checked as the online path checks it
//!   (Fill's sha256, Purpur's md5, Mojang's sha1; Fabric's launcher, which has no published
//!   digest, as first downloaded). A lock file's or a recipe's word never is: one client's recipe
//!   can't make another's build resolve to a different jar. A Fabric bake whose libraries or
//!   vanilla jar fail their check [`forget`]s the build, so the next resolve asks again.
//! - **A recipe's `server.sha256`** must match the recorded build, as it must match the API's.
//!   Without an entry the API is asked, whatever jar the pin names.
//! - **A jar in the store is trusted as published** (verified on download, written once,
//!   read-only), as a lock's jar is: an entry doesn't rehash it.

use super::Resolver;
use crate::digest::Sha256Hex;
use crate::lock::LockedServer;
use crate::recipe::{Build, Server, ServerSource, ServerType};
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The entries' format: bumped whenever a pinned build would resolve to a different lock, so
/// older entries are asked for again rather than replayed.
pub const FORMAT: u32 = 1;

/// One recorded build.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    format: u32,
    /// The API endpoint it was resolved through ([`super::Endpoints`]).
    api: String,
    server: LockedServer,
}

/// The key of a fully pinned build: its type, version and build number, or Fabric's game,
/// loader and installer. `None` for anything else (an unmanaged type, an unpinned or invalid
/// spec).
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

/// The key a resolved server is recorded under (never a custom jar's).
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

/// Whether file `name` is shaped as a key (a managed type, then `+`): what
/// `snapshots::prune` may remove from the index.
pub fn is_key(name: &str) -> bool {
    name.split_once('+')
        .is_some_and(|(kind, _)| ServerType::from(kind).managed())
}

fn path(store: &Store, key: &str) -> PathBuf {
    store.servers_index_dir().join(key)
}

/// The entry at `p`, when it is one of this [`FORMAT`] recorded under its own key.
fn read_entry(p: &Path) -> Option<Entry> {
    let e: Entry = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
    let name = p.file_name()?.to_str()?;
    (e.format == FORMAT && key_of(&e.server).as_deref() == Some(name)).then_some(e)
}

/// The jar the entry at `p` names, if it is a usable entry (prune removes any other, and one
/// whose jar is gone).
pub fn entry_blob(p: &Path) -> Option<Sha256Hex> {
    read_entry(p).map(|e| e.server.sha256)
}

/// Build `key` as resolved through `api`, while its jar is in the store.
pub fn lookup(store: &Store, key: &str, api: &str) -> Option<LockedServer> {
    read_entry(&path(store, key))
        .filter(|e| e.api == api && store.blob(&e.server.sha256).is_file())
        .map(|e| e.server)
}

/// Records `l`, a build just resolved through `api` with its jar in the store. Best effort, as
/// the sha512 index: without it the build is only asked for again.
pub fn record(store: &Store, api: &str, l: &LockedServer) {
    let Some(key) = key_of(l) else { return };
    if lookup(store, &key, api).as_ref() == Some(l) {
        return;
    }
    let entry = Entry {
        format: FORMAT,
        api: api.to_owned(),
        server: l.clone(),
    };
    let json = serde_json::to_vec_pretty(&entry).expect("an entry serializes");
    let p = path(store, &key);
    if let Err(e) = crate::fsx::write_atomic(&p, &json, 0o644) {
        crate::logln!("propel: {} was not recorded: {e}", p.display());
    }
}

/// Drops the record of build `key` (absent is fine): the next resolve asks its API again.
pub fn forget(store: &Store, key: &str) {
    let p = path(store, key);
    if let Err(e) = std::fs::remove_file(&p)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        crate::logln!("propel: {} was not removed: {e}", p.display());
    }
}

impl Resolver<'_> {
    /// The API endpoint a managed `kind` is resolved through.
    pub(super) fn api(&self, kind: &ServerType) -> &str {
        match kind {
            ServerType::Purpur => &self.endpoints.purpur,
            ServerType::Fabric => &self.endpoints.fabric_meta,
            _ => &self.endpoints.fill,
        }
    }

    /// The recorded build with these parts, when this resolver's API resolved it and its jar is
    /// in the store.
    pub(super) fn recorded(
        &self,
        kind: &ServerType,
        version: &str,
        build: Option<u32>,
        loader: Option<&str>,
        installer: Option<&str>,
    ) -> Option<LockedServer> {
        let key = key(kind, version, build, loader, installer)?;
        lookup(self.store, &key, self.api(kind))
    }

    /// The build recipe server `s` pins, when the store has it recorded. `None` when the API must
    /// be asked.
    pub(super) fn known(&self, s: &Server) -> Option<LockedServer> {
        let ServerSource::Managed { version, build } = &s.source else {
            return None;
        };
        match build {
            Build::Number(n) => self.recorded(&s.kind, version, Some(*n), None, None),
            Build::Loader(l) => self.recorded(&s.kind, version, None, Some(l), s.installer.as_deref()),
            Build::LatestStable => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const API: &str = "https://fill.test/v3";

    fn build(kind: ServerType, version: &str, n: u32) -> LockedServer {
        LockedServer::managed(kind, version, Some(n), "", Sha256Hex::of(b"jar"))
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
        // Not a whole build: no build, Fabric without its installer, an unsafe part, not managed.
        assert_eq!(k(ServerType::Paper, "26.3", None, None, None), None);
        assert_eq!(k(ServerType::Fabric, "26.3", None, Some("0.20.1"), None), None);
        assert_eq!(k(ServerType::Fabric, "26.3", Some(1), None, None), None);
        assert_eq!(k(ServerType::Paper, "26/3", Some(1), None, None), None);
        assert_eq!(k(ServerType::Fabric, "26.3", None, Some("a/b"), Some("1")), None);
        assert_eq!(k(ServerType::Other("x".into()), "1", Some(1), None, None), None);
        assert_eq!(k(ServerType::Vanilla, "1", Some(1), None, None), None);
        assert_eq!(k(ServerType::Paper, "26.3", Some(1), Some("x"), None), None);
        // A custom jar is never a build.
        let mut l = build(ServerType::Paper, "26.3", 1);
        assert_eq!(key_of(&l).as_deref(), Some("paper+26.3+1"));
        l.jar = Some("fork.jar".into());
        assert_eq!(key_of(&l), None);
        // What prune may touch.
        assert!(is_key("paper+26.3+1") && is_key("fabric+x"));
        assert!(!is_key("README") && !is_key("vanilla+1+1") && !is_key(".paper+1.tmp"));
    }

    #[test]
    fn an_entry_is_a_hint_its_jar_name_api_and_format_must_back() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        let l = build(ServerType::Paper, "26.3", 7);
        let key = "paper+26.3+7";
        // No jar: the entry counts for nothing.
        record(&store, API, &l);
        assert_eq!(lookup(&store, key, API), None);
        store
            .ingest(&b"jar"[..], &crate::store::Check::default())
            .unwrap();
        assert_eq!(lookup(&store, key, API), Some(l.clone()));
        assert_eq!(entry_blob(&path(&store, key)), Some(l.sha256));
        // Through another endpoint, it isn't this resolver's.
        assert_eq!(lookup(&store, key, "https://mirror.test/v3"), None);
        // An entry under another build's key, of another format, or unreadable, is nothing.
        std::fs::copy(path(&store, key), path(&store, "paper+26.3+8")).unwrap();
        assert_eq!(lookup(&store, "paper+26.3+8", API), None);
        assert_eq!(entry_blob(&path(&store, "paper+26.3+8")), None);
        let old = std::fs::read_to_string(path(&store, key))
            .unwrap()
            .replace(&format!("\"format\": {FORMAT}"), "\"format\": 0");
        std::fs::write(path(&store, "paper+26.3+9"), old.replace("+7", "+9")).unwrap();
        assert_eq!(entry_blob(&path(&store, "paper+26.3+9")), None);
        std::fs::write(path(&store, "paper+26.3+9"), b"torn").unwrap();
        assert_eq!(lookup(&store, "paper+26.3+9", API), None);
        // A custom jar is never recorded.
        let mut jar = l.clone();
        jar.jar = Some("fork.jar".into());
        record(&store, API, &jar);
        assert_eq!(std::fs::read_dir(store.servers_index_dir()).unwrap().count(), 3);
        // Forgotten, it is gone; forgetting it again is fine.
        forget(&store, key);
        assert_eq!(lookup(&store, key, API), None);
        forget(&store, key);
    }

    #[cfg(unix)]
    #[test]
    fn an_index_that_cannot_be_written_or_cleared_is_only_logged() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        std::fs::create_dir_all(store.home.join("blobs")).unwrap();
        std::fs::write(store.servers_index_dir(), b"in the way").unwrap();
        let l = build(ServerType::Purpur, "26.2", 1);
        record(&store, API, &l);
        assert_eq!(lookup(&store, "purpur+26.2+1", API), None);
        forget(&store, "purpur+26.2+1");
    }
}
