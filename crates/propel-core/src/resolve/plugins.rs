//! Remote plugins resolved on their own (`POST /v1/plugins/resolve`), without a recipe around them:
//! for a client that builds a recipe's plugins into something of its own and must end up with the
//! very jars a build would install. The sources, the checks, the lock's pins and the store are the
//! recipe resolution's ([`Resolver::resolve`]); what comes back is each jar's name and digest.

use super::{Fetches, JarKind, Resolver, modrinth, no_jar_name, pin, url_file_name};
use crate::assets::download::download_failed;
use crate::digest::Sha256Hex;
use crate::lock::{LOCK_FILE, Lock, LockedPlugin};
use crate::recipe::{
    Plugin, ServerType, is_http, is_plain_jar_name, parse_plugin_shorthand, parse_server_type,
};
use crate::{PropelError, Result};
use propel_proto::api::{ResolvePluginSpec, ResolvePluginsRequest, ResolvePluginsResponse, ResolvedPlugin};

/// A request, checked: remote plugins only, for a server that takes them.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginList {
    kind: ServerType,
    /// The game version, when the request (or, for Fabric, its lock) names one.
    version: Option<String>,
    plugins: Vec<Plugin>,
    lock: Option<Lock>,
    offline: bool,
}

/// `paper`, or a recipe's `server.type` (`paper@26.3#273`; what it pins beyond the version decides
/// nothing here).
fn server(s: &str) -> std::result::Result<(ServerType, Option<String>), String> {
    let (kind, version) = if s.contains('@') {
        let (kind, version, _) = parse_server_type(s).map_err(|e| format!("server_type: {e}"))?;
        (kind, Some(version))
    } else {
        (ServerType::from(s), None)
    };
    if !kind.takes_plugins() && !kind.takes_mods() {
        let known: Vec<&str> = ServerType::KNOWN
            .iter()
            .copied()
            .filter(|k| {
                let k = ServerType::from(*k);
                k.takes_plugins() || k.takes_mods()
            })
            .collect();
        return Err(format!(
            "server_type: {s:?} is no server software that takes plugins ({})",
            known.join(", ")
        ));
    }
    match &version {
        Some(v) if !super::fill::valid_version(v) => {
            Err(format!("server_type: {v:?} is not a {} version", kind.title()))
        }
        _ => Ok((kind, version)),
    }
}

/// What a recipe would make of `spec`, when it is remote.
fn plugin(spec: &ResolvePluginSpec) -> std::result::Result<Plugin, String> {
    match spec {
        ResolvePluginSpec::Shorthand(s) if is_http(s) => Err(format!(
            "{s:?}: a URL plugin needs its sha256: {{\"url\": …, \"sha256\": …}}"
        )),
        ResolvePluginSpec::Shorthand(s) => match parse_plugin_shorthand(s)? {
            Plugin::Modrinth { project, .. } if !modrinth::valid_project(&project) => {
                Err(format!("{project:?} is not a Modrinth project id or slug"))
            }
            Plugin::Path { path } => Err(format!(
                "{path:?} is a local path, which the daemon never reads (use \
                 modrinth:<project>@<version>, or url and sha256)"
            )),
            p => Ok(p),
        },
        ResolvePluginSpec::Url(u) => {
            if !is_http(&u.url) {
                return Err("url: must be http(s)".into());
            }
            if url_file_name(&u.url).is_none() {
                return Err(format!("url: {}", no_jar_name(&u.url)));
            }
            let sha256 = Sha256Hex::from_api(&u.sha256).map_err(|e| format!("sha256: {e}"))?;
            Ok(Plugin::Url {
                url: u.url.clone(),
                sha256,
            })
        }
    }
}

impl PluginList {
    /// The plugins, in the request's order; never a local path.
    pub fn plugins(&self) -> &[Plugin] {
        &self.plugins
    }

    /// Where they go and which versions fit.
    fn jar_kind(&self) -> JarKind<'_> {
        if self.kind.takes_mods() {
            JarKind::mods(self.version.as_deref())
        } else {
            JarKind::plugins(&self.kind)
        }
    }

    /// Checks `req`: `invalid_argument` with every problem of its server and plugins, or the lock's
    /// own error.
    pub fn parse(req: &ResolvePluginsRequest) -> Result<PluginList> {
        let mut problems = Vec::new();
        let server = server(&req.server_type).map_err(|e| problems.push(e)).ok();
        let mut plugins = Vec::with_capacity(req.plugins.len());
        for (i, spec) in req.plugins.iter().enumerate() {
            match plugin(spec) {
                Ok(p) => plugins.push(p),
                Err(e) => problems.push(format!("plugins[{i}]: {e}")),
            }
        }
        let Some((kind, version)) = server.filter(|_| problems.is_empty()) else {
            return Err(PropelError::InvalidArgument(problems.join("; ")));
        };
        let lock = req
            .lock
            .as_deref()
            .map(|text| Lock::from_toml(text, Some(LOCK_FILE)))
            .transpose()?;
        // A lock pins mods for a game version: the one it has itself, if the request names none.
        let version = version.or_else(|| {
            lock.as_ref()
                .map(|l| &l.server)
                .filter(|s| kind.takes_mods() && s.kind == kind && super::fill::valid_version(&s.version))
                .map(|s| s.version.clone())
        });
        Ok(PluginList {
            kind,
            version,
            plugins,
            lock,
            offline: req.offline,
        })
    }
}

impl Resolver<'_> {
    /// Every plugin of `list`, its jar in the store, in the list's order. The APIs are asked, and
    /// then the jars downloaded, [`super::fetch::THREADS`] at a time; a jar the store has is not
    /// downloaded. What doesn't exist (a project, a version) is `recipe_invalid`, as in a build.
    pub fn plugins(&self, list: &PluginList) -> Result<ResolvePluginsResponse> {
        let invalid = |msg: String| PropelError::recipe_invalid(None, msg);
        let kind = list.jar_kind();
        let pins = list.lock.as_ref().map(|l| {
            if list.kind.takes_mods() {
                &l.mods
            } else {
                &l.plugins
            }
        });
        let pinned = |p: &Plugin| pins.and_then(|l| l.iter().find(|l| l.resolves(p, &kind.target)));
        if list.offline {
            for p in &list.plugins {
                self.check_here(&kind, p, pinned(p))?;
            }
        }
        let urls = self.unlocked_urls(&kind, &list.plugins, pins);
        let ((), mut answers) = self.ahead(&urls, || Ok(()))?;
        let mut jars = Vec::with_capacity(list.plugins.len());
        let (mut pending, mut fetches) = (Vec::new(), Fetches::default());
        for (i, p) in list.plugins.iter().enumerate() {
            let jar = match p {
                Plugin::Modrinth { project, version } => {
                    let (jar, job) = self.modrinth_jar(
                        i,
                        &kind,
                        project,
                        version,
                        pinned(p),
                        &mut |_| {},
                        &invalid,
                        &mut answers,
                        &mut fetches,
                    )?;
                    pending.extend(job.map(|job| (i, job)));
                    jar
                }
                Plugin::Url { url, sha256 } => self.url_jar(i, &kind, url, sha256, &invalid, &mut fetches)?,
                Plugin::Path { .. } => unreachable!("PluginList::parse refuses local paths"),
            };
            jars.push(jar);
        }
        let got = self.fetch_all(&fetches.jobs, &mut |_| {})?;
        pin(&mut jars, pending, &got);
        self.check_folia(&list.kind, &jars, &invalid)?;
        // The same jar twice is harmless; two that a build would install under one name are not.
        for (i, a) in jars.iter().enumerate() {
            let other = |b: &&LockedPlugin| b.dest() == a.dest() && b.sha256() != a.sha256();
            if jars[..i].iter().any(|b| other(&b)) {
                return Err(invalid(format!("two different plugins write {:?}", a.dest())));
            }
        }
        let plugins = jars
            .iter()
            .map(|j| self.resolved(&kind, j))
            .collect::<Result<_>>()?;
        Ok(ResolvePluginsResponse { plugins })
    }

    /// Offline, `p` is pinned and its jar in the store, or the download it takes is refused.
    fn check_here(&self, kind: &JarKind, p: &Plugin, pinned: Option<&LockedPlugin>) -> Result<()> {
        let (url, why) = match (p, pinned) {
            (Plugin::Modrinth { project, version }, None) => (
                self.modrinth_url(kind, project),
                format!("no lock pins modrinth:{project}@{version}"),
            ),
            (Plugin::Url { url, sha256 }, _)
            | (Plugin::Modrinth { .. }, Some(LockedPlugin::Modrinth { url, sha256, .. }))
                if !self.store.blob(sha256).is_file() =>
            {
                (url.clone(), format!("blob sha256:{sha256} is not in the store"))
            }
            _ => return Ok(()),
        };
        Err(download_failed(
            &url,
            format!("the request is offline, and {why}"),
        ))
    }

    fn resolved(&self, kind: &JarKind, jar: &LockedPlugin) -> Result<ResolvedPlugin> {
        // It becomes a file in a directory of the client's, and a lock or Modrinth may say anything.
        let filename = jar
            .dest()
            .strip_prefix(kind.key)
            .and_then(|f| f.strip_prefix('/'))
            .filter(|f| is_plain_jar_name(f))
            .ok_or_else(|| {
                let dest = jar.dest();
                PropelError::recipe_invalid(
                    None,
                    format!("{dest:?} is not a plain jar file name in {}/", kind.key),
                )
            })?;
        let sha256 = jar.sha256();
        let (_, bytes) = self.store.open_blob(&sha256)?;
        // Its client fetches it next: a prune spares it meanwhile.
        self.store.renew_blob(&sha256);
        Ok(ResolvedPlugin {
            filename: filename.to_owned(),
            sha256: format!("sha256:{sha256}"),
            bytes,
        })
    }
}

#[cfg(test)]
mod tests;
