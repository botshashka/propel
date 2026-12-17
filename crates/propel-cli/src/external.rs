//! Plugins: `propel NAME ARGS…`, for a NAME that is no built-in command, runs the program
//! `propel-NAME` with ARGS exactly as typed (as `git` and `kubectl` do).
//!
//! `dev`, `create` and `new` are Propel Dev's: all three run `propel-dev`, with the subcommand to
//! run as its first argument.
//!
//! A plugin takes `propel`'s place: on Unix by `exec`, so the terminal's signals (a Ctrl-C it
//! cleans up after), a supervisor's, its exit status and its death by a signal are all its own. On
//! Windows `propel` waits for it, leaving Ctrl-C to it, and exits with its code.

use crate::cli::{Cli, Global};
use clap::CommandFactory;
use clap::error::{ContextKind, ContextValue};
use propel_core::PropelError;
use propel_proto::ErrorCode;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Propel Dev's binary and the subcommands that invoke it (`propel <name>` → `propel-dev <sub>`).
const PROPEL_DEV: &str = "propel-dev";
const PROPEL_DEV_COMMANDS: [(&str, &str); 3] = [("dev", "dev"), ("create", "create"), ("new", "create")];

/// What a plugin gets in its environment, next to everything `propel` itself was given
/// (`PROPEL_API_TOKEN`, `PROPEL_HOME`, …). `PROPEL_BIN` is this `propel`, to call back into;
/// `PROPEL_HOST` the daemon `--host` names. The others are this invocation's global flags: they
/// are unset without the flag, so a plugin that runs `propel` doesn't pass its own on.
const ENV_BIN: &str = "PROPEL_BIN";
const ENV_HOST: &str = "PROPEL_HOST";
const ENV_JSON: &str = "PROPEL_JSON";
const ENV_QUIET: &str = "PROPEL_QUIET";
const ENV_VERBOSE: &str = "PROPEL_VERBOSE";

/// Where plugins are looked up.
#[derive(Debug, Clone, Default)]
pub struct Search {
    /// This `propel` (`current_exe()`, which is already canonicalized on Linux): a plugin beside
    /// it (or beside what it links to) wins over any on `path`, so an install finds the companion
    /// it came with.
    pub exe: Option<PathBuf>,
    /// `$PATH`.
    pub path: Option<OsString>,
}

impl Search {
    pub fn from_env() -> Search {
        Search {
            exe: std::env::current_exe().and_then(std::path::absolute).ok(),
            path: std::env::var_os("PATH"),
        }
    }

    /// The first runnable `program`. A `PATH` entry that isn't absolute (an empty one, `.`) is
    /// skipped: which program runs never depends on the working directory.
    fn find(&self, program: &str) -> Option<PathBuf> {
        let exes = self
            .exe
            .iter()
            .flat_map(|e| [Some(e.clone()), e.canonicalize().ok()]);
        let beside = exes.flatten().filter_map(|e| Some(e.parent()?.to_path_buf()));
        beside
            .chain(self.path.iter().flat_map(std::env::split_paths))
            .filter(|d| d.is_absolute())
            .find_map(|d| in_dir(&d, program))
    }
}

#[cfg(unix)]
fn in_dir(dir: &Path, program: &str) -> Option<PathBuf> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let p = dir.join(program);
    let m = p.metadata().ok()?;
    if !m.is_file() {
        return None;
    }
    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a NUL-terminated path for the duration of the call.
    (unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0).then_some(p)
}

/// Only what Windows can start by itself: the rest of `PATHEXT` (`.JS`, `.VBS`, …) needs a shell.
#[cfg(windows)]
fn in_dir(dir: &Path, program: &str) -> Option<PathBuf> {
    ["exe", "cmd", "bat"]
        .iter()
        .map(|ext| dir.join(format!("{program}.{ext}")))
        .find(|p| p.is_file())
}

/// A plugin's program name and arguments.
#[derive(Debug, PartialEq, Eq)]
struct Invocation {
    program: String,
    args: Vec<OsString>,
}

/// What `propel NAME REST…` runs; `None` when NAME can't be a plugin's (it would be part of a
/// path, so only letters, digits, `-` and `_` are).
fn invocation(name: &OsStr, rest: &[OsString]) -> Option<Invocation> {
    let name = name.to_str().filter(|n| {
        !n.is_empty()
            && n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })?;
    let (program, sub) = match PROPEL_DEV_COMMANDS.iter().find(|(n, _)| *n == name) {
        Some(&(_, sub)) => (PROPEL_DEV.to_owned(), Some(sub)),
        None => (format!("propel-{name}"), None),
    };
    let args = sub.map(OsString::from).into_iter().chain(rest.iter().cloned());
    Some(Invocation {
        program,
        args: args.collect(),
    })
}

/// The command that runs the plugin `args` (its name, then its arguments) asks for.
fn command(search: &Search, global: &Global, args: &[OsString]) -> Result<Command, PropelError> {
    let (name, rest) = args
        .split_first()
        .ok_or_else(|| PropelError::internal("a plugin without a name"))?;
    let Some(i) = invocation(name, rest) else {
        return Err(unrecognized(name, None));
    };
    let Some(path) = search.find(&i.program) else {
        return Err(if i.program == PROPEL_DEV {
            PropelError::EnvUnsupported {
                message: format!(
                    "`propel {}` needs Propel Dev, which isn't installed",
                    name.display()
                ),
                remedy: Some(format!(
                    "install Propel Dev, or put `{PROPEL_DEV}` next to `propel` or on PATH"
                )),
            }
        } else {
            unrecognized(name, Some(&i.program))
        });
    };
    let mut c = Command::new(path);
    c.args(i.args);
    let verbose = (global.verbose > 0).then(|| global.verbose.to_string().into());
    let env: [(&str, Option<OsString>); 5] = [
        (ENV_BIN, search.exe.clone().map(Into::into)),
        (ENV_HOST, global.host.as_ref().map(|h| h.to_string().into())),
        (ENV_JSON, global.json.then(|| "1".into())),
        (ENV_QUIET, global.quiet.then(|| "1".into())),
        (ENV_VERBOSE, verbose),
    ];
    for (key, value) in env {
        match value {
            Some(v) => c.env(key, v),
            None => c.env_remove(key),
        };
    }
    Ok(c)
}

/// No built-in command and no plugin (`program`, unless the name can't be one's) is called `name`:
/// the closest built-in as the hint, as clap would suggest it, else the help.
fn unrecognized(name: &OsStr, program: Option<&str>) -> PropelError {
    // `Cli` itself takes any name, as a plugin's: ask a command that has the built-ins and Propel
    // Dev's known entry points only, so typos like `creat` suggest `create` rather than `reset`.
    let similar = clap::Command::new("propel")
        .subcommands(
            Cli::command()
                .get_subcommands()
                .filter(|c| !c.is_hide_set())
                .cloned()
                .chain(PROPEL_DEV_COMMANDS.iter().map(|(n, _)| clap::Command::new(*n))),
        )
        .try_get_matches_from([OsStr::new("propel"), name])
        .err()
        .and_then(|e| match e.get(ContextKind::SuggestedSubcommand) {
            // Sorted by similarity, the closest last.
            Some(ContextValue::Strings(s)) => s.last().cloned(),
            _ => None,
        });
    let name = name.to_string_lossy();
    let message = match program {
        Some(p) => {
            format!("unrecognized subcommand {name:?}, and no plugin `{p}` found next to propel or on PATH")
        }
        None => format!("unrecognized subcommand {name:?}"),
    };
    let hint = similar.map_or_else(|| "propel --help".to_owned(), |s| format!("propel {s}"));
    crate::hinted(
        ErrorCode::InvalidArgument,
        message,
        &hint,
        serde_json::Value::Null,
    )
}

/// Runs the plugin `args` (its name, then its arguments) ask for in place of this process, with
/// its stdio. Returns only when it can't, with the reason.
pub(crate) fn run(search: &Search, global: &Global, args: &[OsString]) -> PropelError {
    match command(search, global, args) {
        Ok(mut c) => {
            let e = exec(&mut c);
            PropelError::EnvUnsupported {
                message: format!("can't run {}: {e}", Path::new(c.get_program()).display()),
                remedy: None,
            }
        }
        Err(e) => e,
    }
}

#[cfg(unix)]
fn exec(c: &mut Command) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    c.exec()
}

#[cfg(windows)]
fn exec(c: &mut Command) -> std::io::Error {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }
    /// Handled, so this process outlives a Ctrl-C the plugin gets too.
    unsafe extern "system" fn leave_to_plugin(_: u32) -> i32 {
        1
    }
    // SAFETY: the handler only returns, and lives as long as the program. Children don't inherit it.
    // Untested in CI: triggering CTRL_C_EVENT requires an attached Windows console session shared
    // with the test runner.
    unsafe {
        SetConsoleCtrlHandler(Some(leave_to_plugin), 1);
    }
    match c.status() {
        // Not through `run`'s `u8`: a Windows exit code has 32 bits.
        #[allow(
            clippy::disallowed_methods,
            reason = "the plugin's own 32-bit exit code, passed through"
        )]
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests;
