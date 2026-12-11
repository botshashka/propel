//! Durable mode's flush (spec §2.3): the `propel-flush` plugin, linked into the server's
//! `plugins/` before the JVM starts, saves every world and the players on the main thread when the
//! console says `propel:flush <nonce>`, and logs `[PropelFlush] done <nonce> ms=<n>` (or
//! `[PropelFlush] failed <nonce>: <why>`). Init waits for that line, then `sync(2)`s.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// The plugin's log prefix (its `plugin.yml` `prefix`).
pub const TAG: &str = "[PropelFlush]";
/// The console command (`<plugin name>:<command>`).
pub const COMMAND: &str = "propel:flush";

/// What the plugin said about one nonce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Failed(String),
}

/// The plugin's verdict on `nonce` if `line` carries one. The nonce must be followed by a space,
/// a colon or the end, so `abc` never matches `abcd`'s line.
pub fn outcome(line: &str, nonce: &str) -> Option<Outcome> {
    let rest = &line[line.find(TAG)? + TAG.len()..];
    let rest = rest.strip_prefix(' ')?;
    let (verdict, rest) = rest.split_once(' ')?;
    let after = rest.strip_prefix(nonce)?;
    if !(after.is_empty() || after.starts_with(' ') || after.starts_with(':')) {
        return None;
    }
    match verdict {
        "done" => Some(Outcome::Done),
        "failed" => Some(Outcome::Failed(after.trim_start_matches(':').trim().to_owned())),
        _ => None,
    }
}

/// A nonce unique to this boot (and, through the clock, very likely across restores of one
/// snapshot): lowercase hex, safe on the console.
pub fn nonce() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    format!("{ns:x}{:x}", SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Links `jar` as `<server>/<link>` (creating `plugins/`), replacing whatever link or file a
/// previous boot left there.
pub fn link_plugin(server_dir: &Path, link: &str, jar: &Path) -> io::Result<()> {
    let at = server_dir.join(link);
    if let Some(parent) = at.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(&at) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io::Error::new(e.kind(), format!("remove {}: {e}", at.display()))),
    }
    std::os::unix::fs::symlink(jar, &at)
        .map_err(|e| io::Error::new(e.kind(), format!("link {}: {e}", at.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_match_only_their_own_nonce() {
        let l = "[12:00:00 INFO]: [PropelFlush] done abc ms=168";
        assert_eq!(outcome(l, "abc"), Some(Outcome::Done));
        assert_eq!(outcome("[PropelFlush] done abc", "abc"), Some(Outcome::Done));
        assert_eq!(outcome(l, "ab"), None);
        assert_eq!(outcome(l, "abcd"), None);
        assert_eq!(
            outcome("[PropelFlush] failed abc: world nope", "abc"),
            Some(Outcome::Failed("world nope".into()))
        );
        assert_eq!(
            outcome("[PropelFlush] failed abc", "abc"),
            Some(Outcome::Failed(String::new()))
        );
        for no in [
            "> propel:flush abc",
            "[PropelFlush] started abc",
            "[PropelFlush]done abc",
            "[PropelFlush] done",
            "[Other] done abc",
        ] {
            assert_eq!(outcome(no, "abc"), None, "{no}");
        }
    }

    #[test]
    fn nonces_differ_and_are_console_safe() {
        let (a, b) = (nonce(), nonce());
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()), "{a}");
    }

    #[test]
    fn the_plugin_link_replaces_an_old_one() {
        let d = tempfile::tempdir().unwrap();
        let jar = d.path().join("flush.jar");
        std::fs::write(&jar, b"PK").unwrap();
        link_plugin(d.path(), "plugins/propel-flush.jar", &jar).unwrap();
        let at = d.path().join("plugins/propel-flush.jar");
        assert_eq!(std::fs::read_link(&at).unwrap(), jar);
        std::fs::remove_file(&at).unwrap();
        std::fs::write(&at, b"stale").unwrap();
        link_plugin(d.path(), "plugins/propel-flush.jar", &jar).unwrap();
        assert_eq!(std::fs::read(&at).unwrap(), b"PK");
        // A directory in the way is an error naming the path.
        std::fs::remove_file(&at).unwrap();
        std::fs::create_dir(&at).unwrap();
        let e = link_plugin(d.path(), "plugins/propel-flush.jar", &jar).unwrap_err();
        assert!(e.to_string().contains("propel-flush.jar"), "{e}");
        // So is a server dir that is a file.
        assert!(link_plugin(&jar, "plugins/x.jar", &jar).is_err());
    }
}
