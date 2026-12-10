//! Recipe resolution (spec §5.3): every input of a recipe turned into a verified, content-
//! addressed blob, the [`Lock`] that records how, and the [`ResolvedRecipe`] whose hash names the
//! result.
//!
//! - **Paper** via Fill v3 ([`fill`]): a pinned build, or the newest `STABLE` one; the jar is
//!   verified against Fill's sha256 (and the recipe's `server.sha256`, when pinned).
//! - **Modrinth** ([`modrinth`]): an exact version → the primary jar, verified by size + sha512.
//! - **URL**: the recipe's sha256 is required and verified.
//! - **Path**: a `.jar`, or every `*.jar` of a directory; **files** and the **world** directory
//!   (a deterministic tar, [`world`]) — all hashed from the local tree on every build.
//!
//! An existing `propel.lock` that matches the recipe pins the remote inputs, like `Cargo.lock`:
//! `latest-stable` stays on the locked build until the lock is deleted. `--locked` additionally
//! refuses any change to the lock — a remote input that isn't locked, or a local file whose hash
//! moved — so CI builds exactly what was committed.

pub mod fill;
pub mod modrinth;
pub mod uploads;
pub mod world;

use crate::assets::download::{Fail, Http, VerifyError, download_failed};
use crate::digest::{Digest, Sha256Hex};
use crate::lock::{LOCK_VERSION, Lock, LockedFile, LockedPlugin, LockedServer, LockedWorld};
use crate::recipe::{Build, Plugin, Recipe, ServerType, expand_path_plugin, normalize_dest};
use crate::resolved::ResolvedRecipe;
use crate::store::{Check, Store};
use crate::{PropelError, Result};
use propel_proto::api::UploadedInputs;
use std::io::Read;
use std::path::Path;

/// Largest API response read (Fill's build list is ~55 KB; Modrinth's version lists ~100 KB).
const MAX_API_BODY: u64 = 16 << 20;

/// An API response that isn't a transport failure.
enum ApiReply {
    Ok(Vec<u8>),
    /// A non-retryable status and its body.
    Status(u16, Vec<u8>),
}

/// API base URLs (tests point them at a scripted transport).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub fill: String,
    pub modrinth: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            fill: fill::BASE.into(),
            modrinth: modrinth::BASE.into(),
        }
    }
}

#[derive(Debug)]
pub struct Resolver<'a> {
    pub http: &'a Http,
    pub store: &'a Store,
    pub endpoints: Endpoints,
}

/// One resolution request.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub recipe: &'a Recipe,
    /// The recipe's directory: `path`, `files` and `world` are relative to it.
    pub dir: &'a Path,
    /// The recipe file, for messages.
    pub origin: Option<&'a str>,
    /// The existing `propel.lock`, if any.
    pub lock: Option<&'a Lock>,
    /// `--locked`.
    pub locked: bool,
    /// The local inputs a client uploaded as blobs (`POST /v1/snapshots`): `path` plugins, files
    /// and the packed world come from these instead of `dir`, which the daemon can't read.
    pub inputs: Option<&'a UploadedInputs>,
}

/// An uploaded input's blob, which must be in the store already (`POST /v1/blobs`).
fn uploaded_blob(store: &Store, sha: &str, what: &str) -> Result<Sha256Hex> {
    let h: Sha256Hex = sha
        .parse()
        .map_err(|_| PropelError::InvalidArgument(format!("{what}: {sha:?} is not a sha256")))?;
    if !store.blob(&h).is_file() {
        return Err(PropelError::InvalidArgument(format!(
            "{what}: blob sha256:{sha} was not uploaded (POST /v1/blobs first)"
        )));
    }
    Ok(h)
}

/// The jars a client uploaded for `path` plugin `i`.
fn uploaded_jars(store: &Store, inputs: &UploadedInputs, i: usize) -> Result<Vec<(String, Sha256Hex)>> {
    let what = format!("inputs.plugins[{i}]");
    let jars = u32::try_from(i)
        .ok()
        .and_then(|i| inputs.plugins.get(&i))
        .ok_or_else(|| PropelError::InvalidArgument(format!("{what}: missing (a `path` plugin's jars)")))?;
    jars.iter()
        .map(|f| {
            // The same names the client uploads (`expand_path_plugin`): `.jar` in any case.
            let plain = !f.name.contains(['/', '\\', '\0']) && crate::recipe::is_plugin_jar_name(&f.name);
            if !plain {
                return Err(PropelError::InvalidArgument(format!(
                    "{what}: {:?} is not a plain `.jar` file name",
                    f.name
                )));
            }
            Ok((f.name.clone(), uploaded_blob(store, &f.sha256, &what)?))
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub resolved: ResolvedRecipe,
    pub lock: Lock,
    /// The lock differs from the existing one (or there was none): write it.
    pub lock_changed: bool,
    /// Blobs fetched over the network by this resolution.
    pub downloads: u32,
}

/// The file name a URL plugin is installed as: its last path segment.
pub fn url_file_name(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let name = path.rsplit('/').next()?;
    let ok = crate::recipe::is_plugin_jar_name(name)
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
    ok.then(|| name.to_owned())
}

fn plugin_dest(file: &str) -> String {
    format!("plugins/{file}")
}

/// Reads an API response of at most [`MAX_API_BODY`] bytes: a longer one is an error, never a
/// silently truncated document.
fn read_body(r: impl Read) -> std::result::Result<Vec<u8>, VerifyError> {
    let mut v = Vec::new();
    r.take(MAX_API_BODY + 1)
        .read_to_end(&mut v)
        .map_err(VerifyError::Read)?;
    if v.len() as u64 > MAX_API_BODY {
        return Err(VerifyError::Mismatch(format!(
            "the response is larger than {} MiB",
            MAX_API_BODY >> 20
        )));
    }
    Ok(v)
}

/// A one-line description of the first way `new` differs from `old`.
pub fn lock_diff(old: &Lock, new: &Lock) -> String {
    if old.server != new.server {
        return format!(
            "server: locked Paper {} build {} ({}), now build {} ({})",
            old.server.version, old.server.build, old.server.sha256, new.server.build, new.server.sha256
        );
    }
    for p in &new.plugins {
        match old.plugins.iter().find(|o| o.dest() == p.dest()) {
            None => return format!("{} is not locked", p.dest()),
            Some(o) if o != p => {
                return format!("{}: locked sha256 {}, now {}", p.dest(), o.sha256(), p.sha256());
            }
            Some(_) => {}
        }
    }
    if let Some(o) = old
        .plugins
        .iter()
        .find(|o| !new.plugins.iter().any(|p| p.dest() == o.dest()))
    {
        return format!("{} is locked but no longer in the recipe", o.dest());
    }
    if old.files != new.files {
        for f in &new.files {
            match old.files.iter().find(|o| o.dest == f.dest) {
                Some(o) if o.sha256 == f.sha256 && o.src == f.src => {}
                Some(o) => return format!("{}: locked sha256 {}, now {}", f.dest, o.sha256, f.sha256),
                None => return format!("file {} is not locked", f.dest),
            }
        }
        return "a locked file is no longer in the recipe".into();
    }
    if old.world != new.world {
        return "[world]: the world directory changed".into();
    }
    format!("recipe_hash: locked {}, now {}", old.recipe_hash, new.recipe_hash)
}

impl Resolver<'_> {
    pub fn resolve(&self, req: &Request, progress: &mut dyn FnMut(String)) -> Result<Outcome> {
        let r = req.recipe;
        r.validate_for_build(req.origin)?;
        let invalid = |msg: String| PropelError::recipe_invalid(req.origin, msg);
        let lock_origin = req.origin.map(|o| {
            crate::fsx::parent_dir(Path::new(o))
                .join(crate::lock::LOCK_FILE)
                .display()
                .to_string()
        });
        let stale = |what: String| {
            PropelError::recipe_invalid(
                lock_origin.as_deref(),
                format!(
                    "--locked: propel.lock is out of date: {what} (run `propel build` without --locked to update it)"
                ),
            )
        };
        if req.locked && req.lock.is_none() {
            return Err(stale("there is no propel.lock".into()));
        }
        let mut downloads = 0;

        // Paper.
        let reusable = req.lock.map(|l| &l.server).filter(|l| {
            l.kind == r.server.kind
                && l.version == r.server.version
                && match r.server.build {
                    Build::LatestStable => true,
                    Build::Number(n) => n == l.build,
                }
                && r.server.sha256.is_none_or(|s| s == l.sha256)
        });
        let server = match reusable {
            Some(l) => l.clone(),
            None if req.locked => {
                return Err(stale(format!(
                    "Paper {} {} is not locked",
                    r.server.version,
                    match r.server.build {
                        Build::Number(n) => format!("build {n}"),
                        Build::LatestStable => "latest-stable".into(),
                    }
                )));
            }
            None => self.fill(r, progress, &invalid)?,
        };
        let check = Check {
            sha256: Some(server.sha256),
            ..Check::default()
        };
        downloads += self.ensure_blob(&server.url, &check, progress)?;

        // Plugins, in recipe order.
        let mut plugins = Vec::new();
        for (i, p) in r.plugins.iter().enumerate() {
            match p {
                Plugin::Modrinth { project, version } => {
                    let locked = req
                        .lock
                        .and_then(|l| l.plugins.iter().find(|l| l.resolves(p)))
                        .cloned();
                    let entry = match locked {
                        Some(l) => l,
                        None if req.locked => {
                            return Err(stale(format!("modrinth:{project}@{version} is not locked")));
                        }
                        None => {
                            downloads += 1;
                            self.modrinth(i, project, version, progress, &invalid)?
                        }
                    };
                    if let LockedPlugin::Modrinth {
                        url, sha512, sha256, ..
                    } = &entry
                    {
                        let check = Check {
                            sha256: Some(*sha256),
                            sha512: Some(*sha512),
                            size: None,
                        };
                        downloads += self.ensure_blob(url, &check, progress)?;
                    }
                    plugins.push(entry);
                }
                Plugin::Url { url, sha256 } => {
                    let file = url_file_name(url).ok_or_else(|| {
                        invalid(format!(
                            "plugins[{i}].url: {url:?} does not end in a plugin jar file name (…/Name-1.0.jar)"
                        ))
                    })?;
                    let check = Check {
                        sha256: Some(*sha256),
                        ..Check::default()
                    };
                    downloads += self.ensure_blob(url, &check, progress)?;
                    plugins.push(LockedPlugin::Url {
                        url: url.clone(),
                        dest: plugin_dest(&file),
                        sha256: *sha256,
                    });
                }
                Plugin::Path { path } if req.inputs.is_some() => {
                    let inputs = req.inputs.expect("checked");
                    for (name, sha256) in uploaded_jars(self.store, inputs, i)? {
                        plugins.push(LockedPlugin::Path {
                            path: path.clone(),
                            dest: plugin_dest(&name),
                            sha256,
                        });
                    }
                }
                Plugin::Path { path } => {
                    for jar in expand_path_plugin(req.dir, path, req.origin)? {
                        let (sha256, _) = self.store.put_blob_file(&jar)?;
                        let name = jar.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
                            invalid(format!("plugins[{i}]: {} has no UTF-8 file name", jar.display()))
                        })?;
                        plugins.push(LockedPlugin::Path {
                            path: path.clone(),
                            dest: plugin_dest(name),
                            sha256,
                        });
                    }
                }
            }
        }

        // Files and the world: always hashed from the local tree.
        let mut files = Vec::new();
        for (i, f) in r.files.iter().enumerate() {
            if let Some(inputs) = req.inputs {
                let what = format!("inputs.files[{i}]");
                let sha = u32::try_from(i)
                    .ok()
                    .and_then(|i| inputs.files.get(&i))
                    .ok_or_else(|| PropelError::InvalidArgument(format!("{what}: missing")))?;
                files.push(LockedFile {
                    src: f.src.clone(),
                    dest: normalize_dest(&f.dest).expect("validated"),
                    sha256: uploaded_blob(self.store, sha, &what)?,
                });
                continue;
            }
            let src = crate::recipe::confine(req.dir, &f.src, &format!("files[{i}].src"), req.origin)?;
            if !src.is_file() {
                return Err(invalid(format!(
                    "files[{i}].src: {} is not a file",
                    src.display()
                )));
            }
            let (sha256, _) = self.store.put_blob_file(&src)?;
            files.push(LockedFile {
                src: f.src.clone(),
                dest: normalize_dest(&f.dest).expect("validated"),
                sha256,
            });
        }
        let world = match (&r.world, req.inputs) {
            (None, _) => None,
            (Some(w), Some(inputs)) => {
                let sha = inputs.world.as_deref().ok_or_else(|| {
                    PropelError::InvalidArgument("inputs.world: missing (the packed world's blob)".into())
                })?;
                Some(LockedWorld {
                    path: w.path.clone(),
                    sha256: uploaded_blob(self.store, sha, "inputs.world")?,
                })
            }
            (Some(w), None) => {
                let root = crate::recipe::confine(req.dir, &w.path, "world.path", req.origin)?;
                let sha256 =
                    self.store
                        .put_blob_with(|out| world::pack(&root, out))
                        .map_err(|e| match e {
                            PropelError::RecipeInvalid { problems, .. } => PropelError::RecipeInvalid {
                                path: req.origin.map(str::to_owned),
                                problems,
                            },
                            other => other,
                        })?;
                Some(LockedWorld {
                    path: w.path.clone(),
                    sha256,
                })
            }
        };

        let mut lock = Lock {
            version: LOCK_VERSION,
            recipe_hash: Digest([0; 32]),
            server,
            plugins,
            files,
            world,
        };
        lock.canonicalize();
        let resolution = lock.resolution(r, req.origin)?;
        let resolved = ResolvedRecipe::new(r, &resolution).map_err(|e| match e {
            PropelError::RecipeInvalid { problems, .. } => PropelError::RecipeInvalid {
                path: req.origin.map(str::to_owned),
                problems,
            },
            other => other,
        })?;
        lock.recipe_hash = resolved.recipe_hash();
        // Compared in canonical order: reordering the recipe's plugins changes nothing.
        let lock_changed = req.lock.map(Lock::canonical).as_ref() != Some(&lock);
        if req.locked && lock_changed {
            return Err(stale(lock_diff(req.lock.expect("checked"), &lock)));
        }
        Ok(Outcome {
            resolved,
            lock,
            lock_changed,
            downloads,
        })
    }

    /// GETs an API URL: the body of a 2xx, the status and body of a non-retryable status, or
    /// the `download_failed` once retries ran out.
    fn api_get(&self, url: &str) -> Result<ApiReply> {
        // The body is read inside the retry loop: a response that breaks off is retried.
        match self
            .http
            .download_with(url, &[("Accept", "application/json")], read_body)
        {
            Ok(body) => Ok(ApiReply::Ok(body)),
            Err(Fail::Status(r)) => {
                let status = r.status;
                Ok(ApiReply::Status(status, read_body(r.body).unwrap_or_default()))
            }
            Err(Fail::Exhausted(m)) => Err(download_failed(url, m)),
            Err(Fail::Fatal(e)) => Err(e),
        }
    }

    fn fill(
        &self,
        r: &Recipe,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
    ) -> Result<LockedServer> {
        let v = &r.server.version;
        if r.server.kind != ServerType::Paper || !fill::valid_version(v) {
            return Err(invalid(format!("server.version: {v:?} is not a Paper version")));
        }
        let base = &self.endpoints.fill;
        let (url, what) = match r.server.build {
            Build::Number(n) => (fill::build_url(base, v, n), format!("Paper {v} build {n}")),
            Build::LatestStable => (
                fill::stable_builds_url(base, v),
                format!("Paper {v} latest-stable"),
            ),
        };
        progress(format!("Resolving {what} (Fill v3)"));
        let body = match self.api_get(&url)? {
            ApiReply::Ok(b) => b,
            ApiReply::Status(404, body) => {
                let e = fill::parse_error(&body).map(|e| e.error).unwrap_or_default();
                return Err(match (e.as_str(), r.server.build) {
                    ("build_not_found", Build::Number(n)) => {
                        invalid(format!("server.build: Paper {v} has no build {n}"))
                    }
                    _ => invalid(format!(
                        "server.version: Paper has no version {v:?} (versions: https://fill.papermc.io/v3/projects/paper)"
                    )),
                });
            }
            ApiReply::Status(status, _) => return Err(download_failed(&url, format!("HTTP {status}"))),
        };
        let bad = |m: String| download_failed(&url, m);
        let build = match r.server.build {
            Build::Number(_) => fill::parse_build(&body).map_err(bad)?,
            Build::LatestStable => {
                let builds = fill::parse_builds(&body).map_err(bad)?;
                fill::latest_stable(&builds).cloned().ok_or_else(|| {
                    invalid(format!(
                        "server.build: Paper {v} has no stable build yet; pin one with paper = \"{v}#<build>\""
                    ))
                })?
            }
        };
        if let Build::Number(n) = r.server.build
            && build.id != n
        {
            return Err(bad(format!(
                "asked for build {n}, Fill answered build {}",
                build.id
            )));
        }
        let d = build.server().map_err(bad)?;
        if let Some(pin) = r.server.sha256
            && pin != d.checksums.sha256
        {
            return Err(invalid(format!(
                "server.sha256: the recipe pins {pin}, but Paper {v} build {} is {}",
                build.id, d.checksums.sha256
            )));
        }
        progress(format!("  Paper {v} build {} ({} bytes)", build.id, d.size));
        Ok(LockedServer {
            kind: ServerType::Paper,
            version: v.clone(),
            build: build.id,
            url: d.url.clone(),
            sha256: d.checksums.sha256,
        })
    }

    fn modrinth(
        &self,
        i: usize,
        project: &str,
        version: &str,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
    ) -> Result<LockedPlugin> {
        if !modrinth::valid_project(project) {
            return Err(invalid(format!(
                "plugins[{i}].project: {project:?} is not a Modrinth project id or slug"
            )));
        }
        progress(format!("Resolving modrinth:{project}@{version}"));
        let url = modrinth::versions_url(&self.endpoints.modrinth, project);
        let body = match self.api_get(&url)? {
            ApiReply::Ok(b) => b,
            ApiReply::Status(404, _) => {
                return Err(invalid(format!(
                    "plugins[{i}]: Modrinth has no project {project:?}"
                )));
            }
            ApiReply::Status(status, _) => return Err(download_failed(&url, format!("HTTP {status}"))),
        };
        let versions = modrinth::parse_versions(&body).map_err(|m| download_failed(&url, m))?;
        let p =
            modrinth::pick(&versions, project, version).map_err(|m| invalid(format!("plugins[{i}]: {m}")))?;
        let check = Check {
            sha256: None,
            sha512: Some(p.sha512),
            size: Some(p.size),
        };
        let sha256 = self.download_blob(&p.url, &check, progress)?;
        Ok(LockedPlugin::Modrinth {
            project: project.to_owned(),
            version: version.to_owned(),
            version_id: p.version_id,
            url: p.url,
            sha512: p.sha512,
            dest: plugin_dest(&p.filename),
            sha256,
        })
    }

    /// Downloads `url` into the blob store unless the blob (`check.sha256`) is already there.
    /// Returns how many downloads it made (0 or 1).
    fn ensure_blob(&self, url: &str, check: &Check, progress: &mut dyn FnMut(String)) -> Result<u32> {
        let sha = check.sha256.expect("ensure_blob needs the sha256");
        if self.store.blob(&sha).is_file() {
            return Ok(0);
        }
        self.download_blob(url, check, progress)?;
        Ok(1)
    }

    fn download_blob(&self, url: &str, check: &Check, progress: &mut dyn FnMut(String)) -> Result<Sha256Hex> {
        progress(format!("  downloading {url}"));
        let r = self
            .http
            .download_with(url, &[], |body| self.store.ingest(body, check));
        match r {
            Ok((sha, _)) => Ok(sha),
            Err(Fail::Status(r)) => Err(download_failed(url, format!("HTTP {}", r.status))),
            Err(Fail::Exhausted(m)) => Err(download_failed(url, m)),
            Err(Fail::Fatal(e)) => Err(e),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
