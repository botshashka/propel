//! The client half of a recipe's local inputs (spec §5.3): `propel-engine build` hashes its `path`
//! plugins and mods, `files`, `world`, a custom server's `jar` and Velocity's
//! `forwarding_secret_file` where they are, uploads each blob the daemon lacks
//! (`HEAD /v1/blobs/sha256:{hex}` first) and names them in the request's
//! [`UploadedInputs`]. The daemon resolves everything else; it never reads the client's tree.

use crate::digest::Sha256Hex;
use crate::recipe::{Plugin, Recipe, ServerSource, confine, expand_path_plugin};
use crate::{PropelError, Result};
use propel_proto::api::{UploadedFile, UploadedInputs};
use sha2::{Digest as _, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// One blob to upload: a file of the client's tree, or the packed world.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    pub sha256: Sha256Hex,
    pub bytes: u64,
    pub path: PathBuf,
    /// What it is, for messages (`plugins[0] LuckPerms.jar`, `world`).
    pub what: String,
}

/// A recipe's local inputs, hashed: the request's [`UploadedInputs`] and the blobs behind them
/// (each once). The packed world is a scratch file, removed when this is dropped.
#[derive(Debug)]
pub struct LocalInputs {
    pub inputs: UploadedInputs,
    pub uploads: Vec<Upload>,
    scratch: Option<PathBuf>,
}

impl Drop for LocalInputs {
    fn drop(&mut self) {
        if let Some(p) = self.scratch.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl LocalInputs {
    /// Whether the recipe has none (nothing to upload, and no `inputs` to send).
    pub fn is_empty(&self) -> bool {
        self.inputs == UploadedInputs::default()
    }

    fn add(&mut self, u: Upload) -> String {
        let sha = u.sha256.to_string();
        if !self.uploads.iter().any(|x| x.sha256 == u.sha256) {
            self.uploads.push(u);
        }
        sha
    }
}

/// Hashes `r` through `w`, returning the sha256 and the byte count.
fn hash_into(mut r: impl Read, mut w: impl Write) -> std::io::Result<(Sha256Hex, u64)> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut n = 0u64;
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        w.write_all(&buf[..k])?;
        n += k as u64;
    }
    Ok((Sha256Hex(h.finalize().into()), n))
}

fn hash_file(path: &Path, what: &str) -> Result<Upload> {
    let f = std::fs::File::open(path).map_err(|e| PropelError::io("read", path, e))?;
    let (sha256, bytes) = hash_into(f, std::io::sink()).map_err(|e| PropelError::io("read", path, e))?;
    Ok(Upload {
        sha256,
        bytes,
        path: path.to_path_buf(),
        what: what.to_owned(),
    })
}

/// A `Write` that hashes what passes through it.
struct Hashing<W> {
    inner: W,
    h: Sha256,
    n: u64,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let k = self.inner.write(buf)?;
        self.h.update(&buf[..k]);
        self.n += k as u64;
        Ok(k)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Collects `r`'s local inputs under its directory `dir`. The packed world goes to a scratch
/// file in `scratch_dir`.
pub fn local_inputs(r: &Recipe, dir: &Path, origin: Option<&str>, scratch_dir: &Path) -> Result<LocalInputs> {
    let mut out = LocalInputs {
        inputs: UploadedInputs::default(),
        uploads: Vec::new(),
        scratch: None,
    };
    for (key, list) in [("plugins", &r.plugins), ("mods", &r.mods)] {
        for (i, p) in list.iter().enumerate() {
            let Plugin::Path { path } = p else { continue };
            let mut jars = Vec::new();
            for jar in expand_path_plugin(dir, path, origin)? {
                let name = jar
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| {
                        PropelError::recipe_invalid(
                            origin,
                            format!("{key}[{i}]: {} has no UTF-8 file name", jar.display()),
                        )
                    })?
                    .to_owned();
                let sha256 = out.add(hash_file(&jar, &format!("{key}[{i}] {name}"))?);
                jars.push(UploadedFile { name, sha256 });
            }
            let map = if key == "mods" {
                &mut out.inputs.mods
            } else {
                &mut out.inputs.plugins
            };
            map.insert(u32::try_from(i).unwrap_or(u32::MAX), jars);
        }
    }
    let single = |rel: &str, what: &str| -> Result<Upload> {
        let src = confine(dir, rel, what, origin)?;
        if !src.is_file() {
            return Err(PropelError::recipe_invalid(
                origin,
                format!("{what}: {} is not a file", src.display()),
            ));
        }
        hash_file(&src, &format!("{what} {rel}"))
    };
    if let ServerSource::Jar(j) = &r.server.source {
        let u = single(j, "server.jar")?;
        out.inputs.server_jar = Some(out.add(u));
    }
    if let Some(f) = &r.server.forwarding_secret_file {
        let u = single(f, "server.velocity.forwarding_secret_file")?;
        out.inputs.forwarding_secret = Some(out.add(u));
    }
    for (i, f) in r.files.iter().enumerate() {
        let what = format!("files[{i}].src");
        let src = confine(dir, &f.src, &what, origin)?;
        if !src.is_file() {
            return Err(PropelError::recipe_invalid(
                origin,
                format!("{what}: {} is not a file", src.display()),
            ));
        }
        let sha = out.add(hash_file(&src, &format!("files[{i}] {}", f.src))?);
        out.inputs.files.insert(u32::try_from(i).unwrap_or(u32::MAX), sha);
    }
    if let Some(w) = &r.world {
        let root = confine(dir, &w.path, "world.path", origin)?;
        std::fs::create_dir_all(scratch_dir).map_err(|e| PropelError::io("create", scratch_dir, e))?;
        let path = scratch_dir.join(format!(".propel-world-{}.tar", crate::store::op_id()));
        let file = std::fs::File::create(&path).map_err(|e| PropelError::io("write", &path, e))?;
        out.scratch = Some(path.clone());
        let mut hw = Hashing {
            inner: std::io::BufWriter::new(file),
            h: Sha256::new(),
            n: 0,
        };
        super::world::pack(&root, &mut hw).map_err(|e| match e {
            PropelError::RecipeInvalid { problems, .. } => PropelError::RecipeInvalid {
                path: origin.map(str::to_owned),
                problems,
            },
            other => other,
        })?;
        hw.flush().map_err(|e| PropelError::io("write", &path, e))?;
        let (sha256, bytes) = (Sha256Hex(hw.h.finalize().into()), hw.n);
        let sha = out.add(Upload {
            sha256,
            bytes,
            path,
            what: "world".into(),
        });
        out.inputs.world = Some(sha);
    }
    Ok(out)
}

// Tested with the resolver it feeds (`resolve::tests`): the same lock either way.
