//! The `propel` CLI. [`run`] is the whole program, with its output streams injected so tests can
//! drive it in-process; `main` only wires stdio and the exit code.

pub mod cli;
pub mod ctx;
pub mod host;

use clap::Parser;
use cli::{BuildArgs, Cli, Cmd, InitArgs};
pub use ctx::Ctx;
use propel_core::recipe::{self, Plugin, Recipe};
use propel_core::{PropelError, Result};
use serde::Serialize;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Output settings shared by every command.
#[derive(Debug, Clone, Copy)]
pub struct Out {
    pub json: bool,
    pub quiet: bool,
    pub verbose: u8,
}

/// Runs `propel` with `args` (including argv[0]) on the real machine; returns the exit code.
pub fn run<I, T>(args: I, out: &mut dyn Write, err: &mut dyn Write) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_with(args, Ctx::from_env, out, err)
}

/// [`run`] against an injected machine (`ctx` is built only once the arguments parse).
pub fn run_with<I, T>(
    args: I,
    ctx: impl FnOnce() -> Result<Ctx>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(c) => c,
        Err(e) => return clap_error(&e, args.iter().any(|a| a == "--json"), out, err),
    };
    let o = Out {
        json: cli.global.json,
        quiet: cli.global.quiet,
        verbose: cli.global.verbose,
    };
    match ctx().and_then(|ctx| dispatch(cli, &ctx, o, out, err)) {
        Ok(()) => 0,
        Err(e) => {
            report(&e, o, err);
            e.exit_code()
        }
    }
}

fn clap_error(e: &clap::Error, json: bool, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    use clap::error::ErrorKind::{DisplayHelp, DisplayHelpOnMissingArgumentOrSubcommand, DisplayVersion};
    match e.kind() {
        DisplayHelp | DisplayVersion => {
            let _ = write!(out, "{}", e.render());
            0
        }
        kind => {
            if json && kind != DisplayHelpOnMissingArgumentOrSubcommand {
                let msg = e.render().to_string();
                let first = msg
                    .lines()
                    .next()
                    .unwrap_or("invalid arguments")
                    .trim_start_matches("error: ");
                report(
                    &PropelError::InvalidArgument(first.to_owned()),
                    Out {
                        json: true,
                        quiet: false,
                        verbose: 0,
                    },
                    err,
                );
            } else {
                let _ = write!(err, "{}", e.render());
            }
            PropelError::InvalidArgument(String::new()).exit_code()
        }
    }
}

/// Renders an error: the `{"error":…}` body with `--json`, else `error[code]: message`.
pub fn report(e: &PropelError, o: Out, err: &mut dyn Write) {
    if o.json {
        let _ = writeln!(
            err,
            "{}",
            serde_json::to_string(&e.to_body()).expect("error bodies serialise")
        );
    } else {
        let _ = writeln!(err, "error[{}]: {e}", e.code());
        if let PropelError::RecipeInvalid { problems, .. } = e
            && problems.len() > 1
        {
            for p in problems {
                let _ = writeln!(err, "  - {p}");
            }
        }
    }
}

pub(crate) fn emit_json<T: Serialize>(out: &mut dyn Write, v: &T) -> Result<()> {
    let s = serde_json::to_string(v).map_err(PropelError::internal)?;
    writeln!(out, "{s}").map_err(PropelError::internal)
}

fn dispatch(cli: Cli, ctx: &Ctx, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    match &cli.cmd {
        Cmd::Version => version(o, out),
        Cmd::Init(a) => init(a, o, out),
        Cmd::Doctor => host::doctor(ctx, o, out),
        Cmd::Setup(a) => host::setup(ctx, a, o, out, err),
        Cmd::Build(a) => {
            check_recipe(a)?;
            not_implemented(&cli.cmd)
        }
        Cmd::Serve(a) => {
            a.validate().map_err(PropelError::InvalidArgument)?;
            host::check_serve_backing(ctx, a)?;
            not_implemented(&cli.cmd)
        }
        Cmd::Vm(_) if !cfg!(target_os = "macos") => Err(PropelError::EnvUnsupported {
            message: "`propel vm` manages the macOS Lima bridge".into(),
            remedy: Some("on Linux the daemon runs natively: `sudo propel setup`".into()),
        }),
        other => not_implemented(other),
    }
}

fn not_implemented(cmd: &Cmd) -> Result<()> {
    Err(PropelError::NotImplemented {
        feature: format!("propel {}", cmd.name()),
        available_in: Some(cmd.milestone().to_owned()),
    })
}

fn version(o: Out, out: &mut dyn Write) -> Result<()> {
    let v = propel_core::version_info();
    if o.json {
        return emit_json(out, &v);
    }
    let init = match &v.guest_init_sha256 {
        Some(s) => s.clone(),
        None => "stub (dev build; `cargo xtask dist` embeds the real guest init)".to_owned(),
    };
    writeln!(
        out,
        "propel {}\n  build       {}\n  api         v{}\n  agent       {}\n  guest-init  {init}",
        v.version, v.build_id, v.api, v.agent_sha256
    )
    .map_err(PropelError::internal)
}

#[derive(Debug, Serialize)]
struct InitResult {
    path: PathBuf,
    name: String,
    paper: String,
    eula_accepted: bool,
}

fn init(a: &InitArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let io = |what: &str, p: &Path, e: std::io::Error| {
        PropelError::Internal(format!("{what} {}: {e}", p.display()))
    };
    std::fs::create_dir_all(&a.dir).map_err(|e| io("create", &a.dir, e))?;
    let path = a.dir.join(recipe::RECIPE_FILE);
    if path.exists() && !a.force {
        return Err(PropelError::InvalidArgument(format!(
            "{} already exists (use --force to overwrite)",
            path.display()
        )));
    }
    let name = match &a.name {
        Some(n) => n.clone(),
        None => {
            let abs = std::fs::canonicalize(&a.dir).map_err(|e| io("resolve", &a.dir, e))?;
            abs.file_name()
                .and_then(|n| n.to_str())
                .and_then(propel_core::scaffold::name_from_dir)
                .unwrap_or_else(|| "propel-server".to_owned())
        }
    };
    let text = propel_core::scaffold::render(&propel_core::scaffold::InitOptions {
        name: name.clone(),
        paper_version: a.paper.clone(),
        accept_eula: a.accept_eula,
    })?;
    let tmp = a.dir.join(format!(".{}.tmp", recipe::RECIPE_FILE));
    std::fs::write(&tmp, &text).map_err(|e| io("write", &tmp, e))?;
    std::fs::rename(&tmp, &path).map_err(|e| io("write", &path, e))?;

    if o.json {
        return emit_json(
            out,
            &InitResult {
                path,
                name,
                paper: a.paper.clone(),
                eula_accepted: a.accept_eula,
            },
        );
    }
    if !o.quiet {
        let w = |out: &mut dyn Write, s: String| writeln!(out, "{s}").map_err(PropelError::internal);
        w(
            out,
            format!(
                "Created {} (snapshot name {name:?}, Paper {})",
                path.display(),
                a.paper
            ),
        )?;
        if !a.accept_eula {
            w(out, "Before building, accept the Minecraft EULA (https://aka.ms/MinecraftEULA): set `eula = true`.".into())?;
        }
        w(
            out,
            format!("Next: propel build {} && propel spawn {name}", a.dir.display()),
        )?;
    }
    Ok(())
}

/// Resolves `propel build [RECIPE]` to a file: a directory means `<dir>/propel.toml`.
pub fn recipe_path(arg: &Path) -> PathBuf {
    if arg.is_dir() {
        arg.join(recipe::RECIPE_FILE)
    } else {
        arg.to_path_buf()
    }
}

/// Everything `build` can check without a daemon: the recipe parses, validates, accepts the
/// EULA, and its local `path` plugins exist.
fn check_recipe(a: &BuildArgs) -> Result<Recipe> {
    let path = recipe_path(&a.recipe);
    let origin = path.display().to_string();
    let text = std::fs::read_to_string(&path).map_err(|e| PropelError::NotFound {
        kind: "recipe".into(),
        id: format!("{origin} ({e})"),
    })?;
    let r = Recipe::from_toml(&text, Some(&origin))?;
    r.validate_for_build(Some(&origin))?;
    if let Some(n) = &a.name {
        recipe::validate_name(n).map_err(|e| PropelError::InvalidArgument(format!("--name {e}")))?;
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    for p in &r.plugins {
        if let Plugin::Path { path } = p {
            recipe::expand_path_plugin(dir, path, Some(&origin))?;
        }
    }
    Ok(r)
}

#[cfg(test)]
mod tests;
