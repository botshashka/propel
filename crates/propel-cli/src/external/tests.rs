use super::*;
use crate::ctx::Ctx;
use clap::Parser;

fn parse(argv: &[&str]) -> Cli {
    Cli::try_parse_from(std::iter::once("propel").chain(argv.iter().copied())).unwrap()
}

/// The global flags and the plugin's name and arguments in `propel ARGV`.
fn external(argv: &[&str]) -> (Global, Vec<OsString>) {
    let cli = parse(argv);
    let crate::cli::Cmd::External(args) = cli.cmd else {
        panic!("{argv:?} is not a plugin: {:?}", cli.cmd)
    };
    (cli.global, args)
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// A plugin file name on this platform.
fn file(program: &str) -> String {
    if cfg!(windows) {
        format!("{program}.cmd")
    } else {
        program.to_owned()
    }
}

/// Puts a file `program` in `dir` that counts as a program (nothing here runs it).
fn plant(dir: &Path, program: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(file(program));
    std::fs::write(&p, "").unwrap();
    chmod(&p, 0o755);
    p
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(windows)]
fn chmod(_: &Path, _: u32) {}

/// A `propel` in `dir/bin`, and `dir/a` then `dir/b` on `PATH`.
fn search(dir: &Path) -> Search {
    Search {
        exe: Some(dir.join("bin").join("propel")),
        path: Some(std::env::join_paths([dir.join("a"), dir.join("b")]).unwrap()),
    }
}

/// `propel ARGV` on a machine that looks plugins up in `search`, none of which may be found.
fn fails(search: &Search, argv: &[&str]) -> crate::testkit::Run {
    let d = tempfile::tempdir().unwrap();
    let ctx = || {
        Ok(Ctx {
            plugins: search.clone(),
            ..Ctx::for_tests(d.path())
        })
    };
    crate::testkit::run_ctx(ctx, argv)
}

#[test]
fn everything_after_a_plugins_name_is_its_own() {
    for argv in [
        &["dev", "--fresh-world", "--port", "25565"][..],
        &["dev", "--help"],
        &["dev", "-h"],
        &["dev", "--version"],
        &["dev", "-V"],
        &["dev"],
        &["create", "my-plugin"],
        &["new", "my-plugin"],
        &["foo", "--bar"],
        // Even propel's own flags, a built-in's name, `--` and an empty argument.
        &["foo", "--json", "-qv", "--host", "not a host", "-m", "x"],
        &["foo", "spawn", "--", "--x", "", "-"],
    ] {
        let (global, args) = external(argv);
        assert_eq!(args, os(argv));
        assert!(!global.json && !global.quiet && global.verbose == 0, "{argv:?}");
    }
    // Flags before the name are propel's.
    let (global, args) = external(&[
        "--host",
        "http://127.0.0.1:7171",
        "--json",
        "-vv",
        "dev",
        "--no-instant",
    ]);
    assert_eq!(args, os(&["dev", "--no-instant"]));
    assert_eq!(global.host.unwrap().to_string(), "http://127.0.0.1:7171");
    assert_eq!((global.json, global.quiet, global.verbose), (true, false, 2));
    // A built-in (or its alias) is never a plugin, and `--help` before a name is propel's.
    for argv in [&["ls"][..], &["checkpoint"], &["networks", "ls"]] {
        assert_ne!(parse(argv).cmd.name(), "external");
    }
    let help = Cli::try_parse_from(["propel", "--help", "dev"]).unwrap_err();
    assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
}

#[cfg(unix)]
#[test]
fn arguments_need_not_be_utf_8() {
    use std::os::unix::ffi::OsStrExt;
    let raw = OsStr::from_bytes(b"caf\xe9");
    let cli = Cli::try_parse_from([OsStr::new("propel"), OsStr::new("foo"), raw]).unwrap();
    let crate::cli::Cmd::External(args) = cli.cmd else {
        panic!()
    };
    assert_eq!(args[1], raw);
    // But a plugin's name is ASCII.
    assert_eq!(invocation(raw, &[]), None);
}

#[test]
fn propel_dev_gets_the_subcommand_to_run() {
    let rest = os(&["x", "--y"]);
    for (name, program, args) in [
        ("dev", "propel-dev", &["dev", "x", "--y"][..]),
        ("create", "propel-dev", &["create", "x", "--y"]),
        ("new", "propel-dev", &["create", "x", "--y"]),
        ("foo", "propel-foo", &["x", "--y"]),
        ("Foo_2-bar", "propel-Foo_2-bar", &["x", "--y"]),
    ] {
        let i = invocation(OsStr::new(name), &rest).unwrap();
        assert_eq!((i.program.as_str(), i.args), (program, os(args)), "{name}");
    }
}

#[test]
fn a_name_that_is_part_of_a_path_is_never_looked_up() {
    let d = tempfile::tempdir().unwrap();
    // What each would reach if it were joined to a directory.
    plant(d.path(), "evil");
    plant(&d.path().join("a").join("propel-a"), "b");
    for name in [
        "../evil", "..", ".", "a/b", "a\\b", "/evil", "C:evil", "a.exe", "a b", "é", "",
    ] {
        assert_eq!(invocation(OsStr::new(name), &[]), None, "{name:?}");
        let r = fails(&search(d.path()), &[name]);
        assert_eq!(r.code, 2, "{name:?}: {}", r.err);
        assert!(r.err.contains("unrecognized subcommand"), "{}", r.err);
        assert!(!r.err.contains("PATH"), "{}", r.err);
    }
}

#[test]
fn a_plugin_beside_propel_wins_over_path_and_path_is_in_order() {
    let d = tempfile::tempdir().unwrap();
    let s = search(d.path());
    assert_eq!(s.find("propel-foo"), None);
    let b = plant(&d.path().join("b"), "propel-foo");
    assert_eq!(s.find("propel-foo"), Some(b));
    let a = plant(&d.path().join("a"), "propel-foo");
    assert_eq!(s.find("propel-foo"), Some(a));
    let beside = plant(&d.path().join("bin"), "propel-foo");
    assert_eq!(s.find("propel-foo"), Some(beside));
    // Nowhere to look.
    assert_eq!(Search::default().find("propel-foo"), None);
}

#[test]
fn what_cannot_run_is_skipped() {
    let d = tempfile::tempdir().unwrap();
    let s = search(d.path());
    std::fs::create_dir_all(d.path().join("bin").join(file("propel-foo"))).unwrap();
    let a = plant(&d.path().join("a"), "propel-foo");
    if cfg!(unix) {
        chmod(&a, 0o644);
    } else {
        // Without an extension Windows can start.
        std::fs::rename(&a, a.with_extension("js")).unwrap();
        std::fs::write(a.with_extension(""), "").unwrap();
    }
    assert_eq!(s.find("propel-foo"), None);
    let b = plant(&d.path().join("b"), "propel-foo");
    assert_eq!(s.find("propel-foo"), Some(b.clone()));
    // An execute bit for group/other alone does not make an owned file runnable by this user.
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        chmod(&a, 0o611);
        assert_eq!(s.find("propel-foo"), Some(b));
    }
}

#[cfg(windows)]
#[test]
fn an_exe_comes_before_a_script() {
    let d = tempfile::tempdir().unwrap();
    let s = search(d.path());
    let cmd = plant(&d.path().join("a"), "propel-foo");
    std::fs::write(cmd.with_extension("bat"), "").unwrap();
    assert_eq!(s.find("propel-foo"), Some(cmd.clone()));
    let exe = cmd.with_extension("exe");
    std::fs::write(&exe, "").unwrap();
    assert_eq!(s.find("propel-foo"), Some(exe));
}

#[cfg(unix)]
#[test]
fn links_are_followed() {
    use std::os::unix::fs::symlink;
    let d = tempfile::tempdir().unwrap();
    let s = search(d.path());
    // A dangling link is no plugin; one to a program is.
    let link = d.path().join("a").join("propel-foo");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(d.path().join("real"), &link).unwrap();
    assert_eq!(s.find("propel-foo"), None);
    plant(d.path(), "real");
    assert_eq!(s.find("propel-foo"), Some(link));
    // A linked `propel` finds the companion beside the link, else beside the real binary.
    let keg = d.path().join("keg");
    let real = plant(&keg, "propel");
    let bin = d.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    symlink(&real, bin.join("propel")).unwrap();
    let companion = plant(&keg, "propel-foo").canonicalize().unwrap();
    assert_eq!(s.find("propel-foo"), Some(companion));
    let beside = plant(&bin, "propel-foo");
    assert_eq!(s.find("propel-foo"), Some(beside));
}

#[test]
fn the_working_directory_is_never_searched() {
    // `crates/propel-cli` is the tests' working directory.
    let here = tempfile::tempdir_in(".").unwrap();
    let dir = PathBuf::from(here.path().file_name().unwrap());
    plant(&dir, "propel-foo");
    let s = Search {
        exe: None,
        path: Some(std::env::join_paths([Path::new(""), &dir]).unwrap()),
    };
    assert_eq!(s.find("propel-foo"), None);
}

#[test]
fn a_plugin_gets_its_arguments_and_propels_flags() {
    let d = tempfile::tempdir().unwrap();
    let s = search(d.path());
    let dev = plant(&d.path().join("a"), "propel-dev");
    let run = |argv: &[&str]| {
        let (global, args) = external(argv);
        let c = command(&s, &global, &args).unwrap();
        let args: Vec<OsString> = c.get_args().map(OsStr::to_owned).collect();
        let env = |k: &str| {
            let v = c.get_envs().find(|(key, _)| *key == k).unwrap().1;
            v.map(|v| v.to_str().unwrap().to_owned())
        };
        let env = [ENV_BIN, ENV_HOST, ENV_JSON, ENV_QUIET, ENV_VERBOSE].map(env);
        (PathBuf::from(c.get_program()), args, env)
    };
    let bin = s.exe.as_ref().map(|p| p.to_str().unwrap().to_owned());
    let some = |v: &str| Some(v.to_owned());
    assert_eq!(
        run(&["--host", "http://127.0.0.1:7171/", "new", "my-plugin", "--json"]),
        (
            dev.clone(),
            os(&["create", "my-plugin", "--json"]),
            [bin.clone(), some("http://127.0.0.1:7171"), None, None, None]
        )
    );
    let (_, _, env) = run(&["--host", "unix:/p.sock", "--json", "-q", "dev"]);
    assert_eq!(
        env,
        [bin.clone(), some("unix:/p.sock"), some("1"), some("1"), None]
    );
    let (_, _, env) = run(&["--host", "unix:/p.sock", "-vv", "dev"]);
    assert_eq!(env, [bin, some("unix:/p.sock"), None, None, some("2")]);
    // No host and no known `propel`: nothing stale is passed on either.
    let (mut global, args) = external(&["dev"]);
    global.host = None;
    let s = Search {
        exe: None,
        ..s.clone()
    };
    let c = command(&s, &global, &args).unwrap();
    assert!(c.get_envs().all(|(_, v)| v.is_none()));
    assert_eq!(c.get_envs().count(), 5);
}

#[test]
fn propel_dev_missing_says_how_to_get_it() {
    let d = tempfile::tempdir().unwrap();
    for name in ["dev", "create", "new"] {
        let r = fails(&search(d.path()), &[name, "--help"]);
        assert_eq!(r.code, 8, "{}", r.err);
        assert_eq!(
            r.err,
            format!(
                "error[env_unsupported]: `propel {name}` needs Propel Dev, which isn't installed; \
                 install Propel Dev, or put `propel-dev` next to `propel` or on PATH\n"
            )
        );
        assert!(r.out.is_empty());
    }
    let e = fails(&search(d.path()), &["--json", "dev"]).error().error;
    assert_eq!(e.code, ErrorCode::EnvUnsupported);
    assert_eq!(
        e.details.unwrap()["remedy"],
        "install Propel Dev, or put `propel-dev` next to `propel` or on PATH"
    );
}

#[test]
fn an_unknown_command_names_the_plugin_and_the_closest_command() {
    let d = tempfile::tempdir().unwrap();
    let r = fails(&search(d.path()), &["foo", "--bar"]);
    assert_eq!(r.code, 2);
    assert_eq!(
        r.err,
        "error[invalid_argument]: unrecognized subcommand \"foo\", and no plugin `propel-foo` found \
         next to propel or on PATH\nhint:  propel --help\n"
    );
    for (typo, hint) in [
        ("spwan", "propel spawn"),
        ("snapshot", "propel snapshots"),
        ("checkpont", "propel checkpoint"),
        ("creat", "propel create"),
        ("craete", "propel create"),
        ("neww", "propel new"),
        ("deve", "propel dev"),
        // Hidden commands stay hidden.
        ("debgu", "propel --help"),
    ] {
        // `--json` counts after the name too: with no plugin to take it, it is propel's.
        for argv in [["--json", typo], [typo, "--json"]] {
            let e = fails(&search(d.path()), &argv).error().error;
            assert_eq!(e.code, ErrorCode::InvalidArgument);
            assert_eq!(e.details.unwrap()["hint"], hint, "{argv:?}");
        }
    }
    let nameless = command(&Search::default(), &external(&["x"]).0, &[]);
    assert_eq!(nameless.unwrap_err().code(), ErrorCode::Internal);
}

#[test]
fn the_real_search_starts_at_this_executable() {
    let s = Search::from_env();
    assert_eq!(
        s.exe.unwrap().canonicalize().unwrap(),
        std::env::current_exe().unwrap().canonicalize().unwrap()
    );
    assert_eq!(s.path, std::env::var_os("PATH"));
}
