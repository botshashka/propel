use super::*;
use crate::cli::{Host, HttpListen, parse_host, parse_http};
use propel_proto::{ErrorBody, ErrorCode, api::VersionInfo};
use serde_json::Value;

struct Run {
    code: u8,
    out: String,
    err: String,
}

fn propel(args: &[&str]) -> Run {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let argv = std::iter::once("propel").chain(args.iter().copied());
    let code = run(argv, &mut out, &mut err);
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

/// `propel ARGS` against a test machine under `d` ([`Ctx::for_tests`]).
fn run_in(d: &std::path::Path, args: &[&str]) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_with(
        std::iter::once("propel").chain(args.iter().copied()),
        || Ok(crate::ctx::Ctx::for_tests(d)),
        &mut out,
        &mut err,
    );
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn json_err(r: &Run) -> ErrorBody {
    serde_json::from_str(r.err.trim())
        .unwrap_or_else(|e| panic!("stderr is not an error body ({e}): {}", r.err))
}

fn pinned_agent_sha() -> String {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/agent/SHA256");
    std::fs::read_to_string(p)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn version_json_reports_the_pinned_agent() {
    let r = propel(&["version", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: VersionInfo = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v.agent_sha256, pinned_agent_sha());
    assert_eq!(v.api, 1);
    assert_eq!(v.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        v.guest_init_sha256,
        propel_core::embedded::GUEST_INIT_SHA256.map(str::to_owned)
    );
    let keys: Vec<String> = serde_json::from_str::<serde_json::Map<String, Value>>(r.out.trim())
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        keys.len(),
        5,
        "exactly {{version, build_id, agent_sha256, guest_init_sha256, api}}: {keys:?}"
    );
    // Global flags work before the subcommand too.
    assert_eq!(propel(&["--json", "version"]).out, r.out);
}

#[test]
fn version_human_lists_every_digest() {
    let r = propel(&["version"]);
    assert_eq!(r.code, 0);
    assert!(
        r.out
            .starts_with(&format!("propel {}\n", env!("CARGO_PKG_VERSION")))
    );
    assert!(r.out.contains(&pinned_agent_sha()));
    assert!(r.out.contains("api         v1"));
    if propel_core::embedded::GUEST_INIT_SHA256.is_none() {
        assert!(r.out.contains("guest-init  stub"));
    }
}

#[test]
fn help_and_clap_version_exit_zero_and_list_every_command() {
    let r = propel(&["--help"]);
    assert_eq!(r.code, 0);
    for c in [
        "setup",
        "init",
        "doctor",
        "build",
        "spawn",
        "reset",
        "ls",
        "exec",
        "logs",
        "ping",
        "kill",
        "snapshots",
        "serve",
        "vm",
        "version",
    ] {
        assert!(
            r.out.contains(&format!("  {c}")),
            "missing {c} in help:\n{}",
            r.out
        );
    }
    for g in ["--json", "--host", "--quiet", "--verbose"] {
        assert!(r.out.contains(g), "missing {g}");
    }
    let v = propel(&["--version"]);
    assert_eq!(
        (v.code, v.out.trim()),
        (0, format!("propel {}", env!("CARGO_PKG_VERSION")).as_str())
    );
    assert_eq!(propel(&["snapshots", "--help"]).code, 0);
}

#[test]
fn no_subcommand_is_a_usage_error() {
    let r = propel(&[]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("Usage"), "{}", r.err);
    // Even with --json, the bare-invocation help goes to stderr as text.
    assert_eq!(propel(&["--json"]).code, 2);
}

#[test]
fn usage_errors_exit_2_and_render_json_bodies() {
    for args in [
        vec!["frobnicate"],
        vec!["exec", "ins_1"],
        vec!["exec", "ins_1", "--shell"],
        vec!["exec", "ins_1", "list", "--shell", "--", "ls"],
        vec!["exec", "ins_1", "--", "ls"],
        vec!["kill"],
        vec!["kill", "a", "--all"],
        vec!["-q", "-v", "version"],
        vec!["spawn", "s", "--timeout", "soon"],
        vec!["spawn", "s", "--count", "0"],
        vec!["spawn", "s", "--clock-offset", "1d1d"],
        vec!["build", "--store", "tape"],
        vec!["serve", "--memory-backing", "4k"],
        vec!["serve", "--http", "localhost"],
        vec!["--host", "tcp://x", "version"],
        vec!["ls", "--bogus"],
    ] {
        let r = propel(&args);
        assert_eq!(r.code, 2, "{args:?}: {}", r.err);
        let mut j = args.clone();
        j.push("--json");
        let rj = propel(&j);
        assert_eq!(rj.code, 2, "{j:?}");
        let body = json_err(&rj);
        assert_eq!(body.error.code, ErrorCode::InvalidArgument, "{j:?}");
        assert!(!body.error.message.is_empty());
    }
}

#[test]
fn unimplemented_commands_exit_8_naming_their_milestone() {
    let cases: &[(&[&str], &str)] = &[
        (&["serve"], "M4"),
        (
            &[
                "serve",
                "--http",
                "off",
                "--session",
                "--idle-exit",
                "10m",
                "--hugepages",
                "static",
                "--max-instances",
                "4",
                "--slots",
                "4",
                "--port-base",
                "30000",
            ],
            "M4",
        ),
        (&["serve", "--http", "0.0.0.0:7171", "--http-allow-remote"], "M4"),
        (&["--host", "http://127.0.0.1:7171", "-vv", "ls"], "M4"),
        (&["--host", "unix:/tmp/p.sock", "--quiet", "ls"], "M4"),
    ];
    // `serve` probes the host's memory backing first: a ready runner's facts keep the result
    // independent of where the tests run (root on a small box would fail the pool trial).
    let ready = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../propel-core/tests/golden/fake-probe/azure-hyperv-nested.json"
    );
    let propel = |args: &[&str]| {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ctx = || {
            let mut c = Ctx::from_env()?;
            c.fake_probe = Some(crate::ctx::load_fake_probe(Path::new(ready))?);
            Ok(c)
        };
        let code = run_with(
            std::iter::once("propel").chain(args.iter().copied()),
            ctx,
            &mut out,
            &mut err,
        );
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    };
    for (args, milestone) in cases {
        let r = propel(args);
        assert_eq!(r.code, 8, "{args:?}: {}", r.err);
        assert!(r.err.starts_with("error[not_implemented]: propel "), "{}", r.err);
        assert!(
            r.err.contains(&format!("(planned: {milestone})")),
            "{args:?}: {}",
            r.err
        );
        // `--json` goes first: after `--` it would be part of a shell argv.
        let j: Vec<&str> = std::iter::once("--json").chain(args.iter().copied()).collect();
        let body = json_err(&propel(&j));
        assert_eq!(body.error.code, ErrorCode::NotImplemented);
        assert_eq!(
            body.error.details.unwrap()["available_in"],
            Value::from(*milestone)
        );
    }
}

#[test]
fn vm_is_macos_only() {
    for sub in [
        &["vm", "start"][..],
        &["vm", "stop"],
        &["vm", "status"],
        &["vm", "shell"],
        &["vm", "destroy"],
        &["vm", "config", "--cpus", "4", "--memory", "8"],
    ] {
        let r = propel(sub);
        assert_eq!(r.code, 8, "{sub:?}");
        if cfg!(target_os = "macos") {
            assert!(r.err.contains("(planned: M5)"), "{}", r.err);
        } else {
            assert!(
                r.err
                    .starts_with("error[env_unsupported]: environment unsupported: `propel vm`"),
                "{}",
                r.err
            );
        }
    }
}

#[test]
fn serve_defaults_enable_loopback_http_and_validate_flags() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["propel", "serve"]).unwrap();
    let Cmd::Serve(a) = cli.cmd else { panic!() };
    assert_eq!(a.listen, Host::Unix("/run/propel/propel.sock".into()));
    assert_eq!(
        a.http,
        HttpListen::On("127.0.0.1:7171".parse().unwrap()),
        "HTTP on by default (spec §5.2)"
    );
    assert_eq!((a.slots, a.port_base), (8, 25600));
    a.validate().unwrap();

    for (args, needle) in [
        (&["serve", "--http", "0.0.0.0:7171"][..], "not loopback"),
        (
            &["serve", "--listen", "http://127.0.0.1:1"],
            "--listen takes unix:PATH",
        ),
        (
            &["serve", "--port-base", "65000", "--slots", "100"],
            "exceeds 65535",
        ),
        (
            &["serve", "--max-instances", "9"],
            "--max-instances must be in 1..=8",
        ),
        (&["serve", "--max-instances", "0"], "--max-instances"),
    ] {
        let r = propel(args);
        assert_eq!(r.code, 2, "{args:?}");
        assert!(r.err.contains(needle), "{args:?}: {}", r.err);
    }
    assert_eq!(
        propel(&["serve", "--http", "[::1]:7171"]).code,
        8,
        "IPv6 loopback is fine"
    );
}

#[test]
fn hosts_parse_and_display() {
    assert_eq!(
        parse_host("unix:/run/propel/propel.sock").unwrap(),
        Host::Unix("/run/propel/propel.sock".into())
    );
    assert_eq!(
        parse_host("http://127.0.0.1:7171/").unwrap(),
        Host::Http("127.0.0.1:7171".into())
    );
    assert_eq!(
        parse_host("http://localhost:7171").unwrap().to_string(),
        "http://localhost:7171"
    );
    assert_eq!(parse_host("unix:/x").unwrap().to_string(), "unix:/x");
    for bad in [
        "unix:",
        "http://",
        "http://:1",
        "http://h",
        "http://h:0",
        "http://h:99999",
        "/run/x.sock",
        "https://h:1",
    ] {
        assert!(parse_host(bad).is_err(), "{bad}");
    }
    assert_eq!(parse_http("off").unwrap(), HttpListen::Off);
    assert!(parse_http("7171").is_err());
    assert_eq!(
        Host::daemon_socket(),
        Host::Unix("/run/propel/propel.sock".into())
    );
    // PROPEL_HOST is honoured (clap env) — checked through the parser directly.
    use clap::Parser;
    let cli = Cli::try_parse_from(["propel", "--host", "unix:/tmp/a.sock", "version"]).unwrap();
    assert_eq!(cli.global.host, Some(Host::Unix("/tmp/a.sock".into())));
}

// ---- init ----------------------------------------------------------------------------------

#[test]
fn init_scaffolds_a_recipe_that_needs_the_eula() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("My Plugin");
    let r = propel(&["init", proj.to_str().unwrap()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("snapshot name \"my-plugin\""), "{}", r.out);
    assert!(r.out.contains("accept the Minecraft EULA"), "{}", r.out);
    let text = std::fs::read_to_string(proj.join("propel.toml")).unwrap();
    let recipe = Recipe::from_toml(&text, None).unwrap();
    assert_eq!(recipe.server.version, "26.3");
    assert!(!recipe.server.eula, "never implied");
    assert!(!proj.join(".propel.toml.tmp").exists());

    // Building it refuses until the EULA is accepted.
    let b = propel(&["build", proj.to_str().unwrap()]);
    assert_eq!(b.code, 2, "{}", b.err);
    assert!(b.err.contains("server.eula: must be true"), "{}", b.err);
}

#[test]
fn init_json_accept_eula_and_overwrite_rules() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().to_str().unwrap();
    let r = propel(&[
        "init",
        p,
        "--accept-eula",
        "--name",
        "lp-demo",
        "--paper",
        "26.4",
        "--json",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["name"], "lp-demo");
    assert_eq!(v["paper"], "26.4");
    assert_eq!(v["eula_accepted"], true);
    assert_eq!(
        v["path"],
        Value::from(dir.path().join("propel.toml").to_str().unwrap())
    );
    let recipe = Recipe::from_toml(
        &std::fs::read_to_string(dir.path().join("propel.toml")).unwrap(),
        None,
    )
    .unwrap();
    recipe.validate_for_build(None).unwrap();

    let again = propel(&["init", p]);
    assert_eq!(again.code, 2);
    assert!(
        again.err.contains("already exists (use --force to overwrite)"),
        "{}",
        again.err
    );
    let forced = propel(&["init", p, "--force", "--quiet"]);
    assert_eq!((forced.code, forced.out.as_str()), (0, ""));
    let recipe = Recipe::from_toml(
        &std::fs::read_to_string(dir.path().join("propel.toml")).unwrap(),
        None,
    )
    .unwrap();
    assert!(!recipe.server.eula, "overwritten without --accept-eula");
}

#[test]
fn init_rejects_bad_names_and_versions() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().to_str().unwrap();
    let r = propel(&["init", p, "--name", "Bad Name", "--json"]);
    assert_eq!(r.code, 2);
    assert_eq!(json_err(&r).error.code, ErrorCode::InvalidArgument);
    assert_eq!(propel(&["init", p, "--paper", "26.3 beta"]).code, 2);
    assert!(!dir.path().join("propel.toml").exists());
    // A directory name with nothing usable falls back to a fixed name.
    let weird = dir.path().join("!!!");
    assert_eq!(propel(&["init", weird.to_str().unwrap()]).code, 0);
    assert!(
        std::fs::read_to_string(weird.join("propel.toml"))
            .unwrap()
            .contains("name   = \"propel-server\"")
    );
}

#[test]
fn init_reports_io_failures_as_internal() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("not-a-dir");
    std::fs::write(&file, b"").unwrap();
    let r = propel(&["init", file.to_str().unwrap(), "--json"]);
    assert_eq!(r.code, 1, "{}", r.err);
    assert_eq!(json_err(&r).error.code, ErrorCode::Internal);
}

// ---- build (local checks) ------------------------------------------------------------------

fn write_recipe(dir: &Path, extra: &str) -> PathBuf {
    let text = format!(
        "schema = 1\nname = \"t\"\n[server]\ntype = \"paper\"\nversion = \"26.3\"\nbuild = \"latest-stable\"\neula = true\n{extra}"
    );
    let p = dir.join("propel.toml");
    std::fs::write(&p, text).unwrap();
    p
}

#[test]
fn build_validates_locally_before_needing_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::create_dir_all(d.join("build/libs")).unwrap();
    std::fs::write(d.join("build/libs/a.jar"), b"PK").unwrap();
    std::fs::write(d.join("build/libs/b.jar"), b"PK").unwrap();
    let recipe = write_recipe(
        d,
        "[[plugins]]\nsource = \"path\"\npath = \"build/libs\"\n[[plugins]]\nsource = \"path\"\npath = \"build/libs/a.jar\"\n",
    );

    // Valid recipe (dir form and file form): the recipe checks pass and the build moves on to
    // the host (`build/tests.rs` covers what it needs there).
    let recipe_ok = |arg: &str| {
        let path = recipe_path(Path::new(arg));
        check_recipe(&path, Some("ok")).map(|_| ())
    };
    for arg in [d.to_str().unwrap(), recipe.to_str().unwrap()] {
        recipe_ok(arg).unwrap();
    }

    // A missing path plugin is a recipe error naming the recipe file.
    write_recipe(
        d,
        "[[plugins]]\nsource = \"path\"\npath = \"build/missing.jar\"\n",
    );
    let r = propel(&["build", d.to_str().unwrap(), "--json"]);
    assert_eq!(r.code, 2, "{}", r.err);
    let body = json_err(&r);
    assert_eq!(body.error.code, ErrorCode::RecipeInvalid);
    assert!(body.error.message.contains("propel.toml") && body.error.message.contains("build/missing.jar"));

    // Bad --name.
    write_recipe(d, "");
    assert_eq!(propel(&["build", d.to_str().unwrap(), "--name", "UPPER"]).code, 2);

    // Several problems are listed one per line.
    write_recipe(d, "[vm]\nvcpus = 0\nmemory_mib = 1\n");
    let r = propel(&["build", d.to_str().unwrap()]);
    assert_eq!(r.code, 2);
    assert!(
        r.err.contains("\n  - vm.memory_mib") && r.err.contains("\n  - vm.vcpus"),
        "{}",
        r.err
    );

    // Unknown keys and missing files.
    std::fs::write(d.join("propel.toml"), "schema = 1\nbogus = true\n").unwrap();
    assert_eq!(propel(&["build", d.to_str().unwrap()]).code, 2);
    let missing = propel(&["build", d.join("nope.toml").to_str().unwrap(), "--json"]);
    assert_eq!(missing.code, 5);
    assert_eq!(json_err(&missing).error.code, ErrorCode::NotFound);
}

#[test]
fn recipe_path_resolution() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(recipe_path(dir.path()), dir.path().join("propel.toml"));
    assert_eq!(
        recipe_path(Path::new("x/custom.toml")),
        PathBuf::from("x/custom.toml")
    );
}

#[test]
fn report_renders_both_formats() {
    let e = PropelError::RecipeInvalid {
        path: Some("p".into()),
        problems: vec!["a".into(), "b".into()],
    };
    let mut buf = Vec::new();
    report(
        &e,
        Out {
            json: false,
            quiet: false,
            verbose: 0,
        },
        &mut buf,
    );
    assert_eq!(
        String::from_utf8(buf).unwrap(),
        "error[recipe_invalid]: invalid recipe p: a; b\n  - a\n  - b\n"
    );
    let mut buf = Vec::new();
    report(
        &e,
        Out {
            json: true,
            quiet: false,
            verbose: 0,
        },
        &mut buf,
    );
    let body: ErrorBody = serde_json::from_slice(&buf).unwrap();
    assert_eq!(
        body.error.details.unwrap()["problems"],
        serde_json::json!(["a", "b"])
    );
}

#[test]
fn command_metadata_is_total() {
    use clap::Parser;
    for args in [
        &["setup"][..],
        &["init"],
        &["doctor"],
        &["build"],
        &["spawn", "s"],
        &["reset"],
        &["ls"],
        &["exec", "i", "l"],
        &["logs", "i"],
        &["ping", "t"],
        &["kill", "--all"],
        &["snapshots", "ls"],
        &["serve"],
        &["vm", "status"],
        &["version"],
        &["debug", "logs"],
    ] {
        let cli = Cli::try_parse_from(std::iter::once("propel").chain(args.iter().copied())).unwrap();
        assert_eq!(cli.cmd.name(), args[0]);
        let implemented = [
            "setup",
            "init",
            "doctor",
            "version",
            "ping",
            "debug",
            "build",
            "snapshots",
            "spawn",
            "reset",
            "ls",
            "exec",
            "logs",
            "kill",
        ]
        .contains(&args[0]);
        assert_eq!(cli.cmd.planned_in().is_none(), implemented, "{}", args[0]);
        assert!(cli.cmd.planned_in().is_none_or(|m| m.starts_with('M')));
    }
}

#[test]
fn clap_errors_become_one_line_json() {
    let r = propel(&["--json", "spawn", "s", "--count", "65"]);
    assert_eq!(r.code, 2);
    let body: serde_json::Value = serde_json::from_str(r.err.trim()).unwrap();
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(msg.contains("65 is not in 1..=64"), "{msg}");
    assert!(!msg.contains("Usage") && !msg.contains('\n'), "{msg}");
    // A typo keeps clap's suggestion.
    let r = propel(&["--json", "doctor", "--jsn"]);
    let body: serde_json::Value = serde_json::from_str(r.err.trim()).unwrap();
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("unexpected argument '--jsn'") && msg.contains("tip:"),
        "{msg}"
    );
    // No subcommand: still JSON.
    let r = propel(&["--json"]);
    assert_eq!(r.code, 2);
    let body: serde_json::Value = serde_json::from_str(r.err.trim()).unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("requires a subcommand")
    );
    assert_eq!(clap_message(""), "invalid arguments");
}

#[test]
fn cli_defaults_come_from_the_api() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["propel", "spawn", "s"]).unwrap();
    let Cmd::Spawn(a) = cli.cmd else { panic!() };
    assert_eq!(a.count, propel_proto::api::DEFAULT_SPAWN_COUNT);
    assert_eq!(a.timeout.as_millis(), propel_proto::api::DEFAULT_READY_TIMEOUT_MS);
    let cli = Cli::try_parse_from(["propel", "exec", "i", "list"]).unwrap();
    let Cmd::Exec(a) = cli.cmd else { panic!() };
    assert_eq!(a.run.idle.as_millis(), propel_proto::api::DEFAULT_EXEC_IDLE_MS);
    assert_eq!(
        a.run.timeout.as_millis(),
        propel_proto::api::DEFAULT_EXEC_TIMEOUT_MS
    );
    assert!(Cli::try_parse_from(["propel", "spawn", "s", "--count", "64"]).is_ok());
}

mod ping {
    use super::*;
    use propel_core::mc::slp::read_packet;
    use std::net::{SocketAddr, TcpListener};

    /// A real Paper 26.3 build 273 status frame, captured from a live server.
    const REAL_STATUS: &[u8] =
        include_bytes!("../../propel-core/tests/golden/mc/slp-status-paper-26.3-b273.bin");

    /// Answers one ping like Paper did: the captured status, then the pong echoing the token.
    fn paper(status: &'static [u8]) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = read_packet(&mut s).unwrap();
            let _ = read_packet(&mut s).unwrap();
            s.write_all(status).unwrap();
            if let Ok((_, token)) = read_packet(&mut s) {
                let mut pong = vec![0x09, 0x01];
                pong.extend_from_slice(&token);
                let _ = s.write_all(&pong);
            }
        });
        a
    }

    #[test]
    fn pings_a_real_paper_status_response() {
        let a = paper(REAL_STATUS).to_string();
        let r = propel(&["ping", &a, "--json"]);
        assert_eq!(r.code, 0, "{}", r.err);
        let v: Value = serde_json::from_str(r.out.trim()).unwrap();
        assert_eq!(
            (v["version"].as_str(), v["protocol"].as_i64()),
            (Some("Paper 26.3"), Some(777))
        );
        assert_eq!(v["players"]["max"], 20);
        let a = paper(REAL_STATUS).to_string();
        let r = propel(&["ping", &a]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(
            r.out.starts_with(&format!(
                "{a}  Paper 26.3 (protocol 777)  0/20 players  \"A Minecraft Server\"  "
            )),
            "{}",
            r.out
        );
    }

    #[test]
    fn hidden_player_counts_render_as_unknown() {
        let r = propel_core::mc::slp::SlpResult {
            address: "a:1".into(),
            version: "v".into(),
            protocol: 1,
            players: None,
            motd: "m".into(),
            latency_ms: 1.0,
            total_ms: 2.0,
        };
        assert!(crate::ping::render(&r).contains("  ?/? players  "));
    }

    #[test]
    fn ping_failures_have_codes() {
        // An instance name nothing answers to.
        let d = tempfile::tempdir().unwrap();
        let r = run_in(d.path(), &["--json", "ping", "lp-demo"]);
        assert_eq!(r.code, ErrorCode::NotFound.exit_code());
        assert_eq!(
            json_err(&propel(&["--json", "ping", "host:notaport"])).error.code,
            ErrorCode::InvalidArgument
        );
        // Refused.
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        assert_eq!(
            json_err(&propel(&["--json", "ping", &free])).error.code,
            ErrorCode::NotFound
        );
        // Accepts, never answers.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let silent = l.local_addr().unwrap().to_string();
        let r = propel(&["--json", "ping", &silent, "--timeout", "200ms"]);
        assert_eq!(json_err(&r).error.code, ErrorCode::Timeout, "{}", r.err);
        // Speaks something else: no Minecraft server there.
        let a = paper(b"\x03\x00\x01x");
        let r = propel(&["--json", "ping", &a.to_string()]);
        assert_eq!(json_err(&r).error.code, ErrorCode::NotFound);
        assert!(r.err.contains("not answering as a Minecraft server"), "{}", r.err);
        drop(l);
        // A bare IP takes the game port.
        assert_eq!(
            crate::ping::address("127.0.0.1").unwrap().unwrap(),
            ["127.0.0.1:25565".parse::<SocketAddr>().unwrap()]
        );
        // A name resolving to several addresses: the one that answers wins.
        let a = paper(REAL_STATUS);
        let r = propel(&["--json", "ping", &format!("localhost:{}", a.port())]);
        assert_eq!(r.code, 0, "{}", r.err);
    }
}

#[test]
fn instance_commands_parse_their_flags() {
    use crate::cli::{MemoryBackingArg, WaitArg};
    for args in [
        &["spawn"][..],
        &["spawn", "lp-demo", "--replace"],
        &["reset"],
        &["reset", "ins_1", "--timeout", "10s"],
        &[
            "spawn",
            "lp-demo",
            "--count",
            "4",
            "--clock-offset",
            "-24h",
            "--wait",
            "none",
            "--wait-capacity",
            "1m",
        ],
        &["spawn", "lp-demo", "--clock-offset", "+30d", "--rebuild-stale"],
        &["kill", "--all"],
        &["kill", "a", "b", "--ignore-missing"],
        &["kill", "--snapshot", "lp-demo"],
        &["ls", "--all", "--snapshot", "x"],
        &[
            "exec",
            "ins_1",
            "lp creategroup x",
            "--expect",
            "created",
            "--idle",
            "100ms",
            "--timeout",
            "5s",
        ],
        &["exec", "ins_1", "--shell", "--", "cat", "/proc/meminfo"],
        &["logs", "ins_1", "-f", "--from", "10"],
        &["ping", "lp-demo", "--timeout", "1s"],
        &["debug", "hold", "/run/propel/instances/ins_1", "--lock-fd", "3"],
    ] {
        Cli::try_parse_from(std::iter::once("propel").chain(args.iter().copied()))
            .unwrap_or_else(|e| panic!("{args:?}: {e}"));
    }
    let cli = Cli::try_parse_from([
        "propel",
        "spawn",
        "s",
        "--memory-backing",
        "hugetlb-2m",
        "--no-inject-entropy",
        "--wait",
        "none",
    ])
    .unwrap();
    let Cmd::Spawn(a) = cli.cmd else { panic!() };
    assert_eq!(
        a.memory_backing,
        MemoryBackingArg::Hugetlb,
        "the spec's name is an alias"
    );
    assert!(a.no_inject_entropy);
    assert_eq!(a.wait, WaitArg::None);
    assert_eq!(a.timeout.as_millis(), 30_000, "30 s by default");
    let cli = Cli::try_parse_from(["propel", "spawn"]).unwrap();
    let Cmd::Spawn(a) = cli.cmd else { panic!() };
    assert_eq!(a.memory_backing, MemoryBackingArg::Auto);
    assert!(!a.no_inject_entropy && a.snapshot.is_none());
}

mod instances {
    use super::*;
    use propel_core::instance::{HOLDER_LOCK, RECORD, Record};
    use propel_proto::api::{
        ClockInfo, Instance, InstancePort, InstanceState, MemoryBacking, PortProto, PortRole, Timings,
    };

    fn inst(id: &str, name: Option<&str>, state: InstanceState) -> Instance {
        Instance {
            id: id.into(),
            name: name.map(str::to_owned),
            snapshot: "snp_01JQ7Z0000000000000000000A".into(),
            state,
            slot: Some(2),
            memory_backing: MemoryBacking::Hugetlb2m,
            ports: vec![
                InstancePort {
                    guest: 25565,
                    proto: PortProto::Tcp,
                    role: Some(PortRole::Game),
                    host: Some("127.0.0.1:25640".into()),
                    direct: Some("10.201.2.2:25565".into()),
                },
                InstancePort {
                    guest: 8100,
                    proto: PortProto::Tcp,
                    role: None,
                    host: Some("127.0.0.1:25641".into()),
                    direct: Some("10.201.2.2:8100".into()),
                },
            ],
            clock: Some(ClockInfo {
                offset_ms: 86_400_000,
                target_ns: 1,
                guest_wall_delta_ms: 3,
                steps: 2,
                rng_injected: 32,
                first_delta_ms: Some(70.0),
                ur0: None,
            }),
            timings_ms: Timings {
                load: Some(12.0),
                step: Some(1.5),
                load_to_slp: Some(61.25),
                api_to_ready: Some(80.0),
                warm: Some(900.0),
                ..Timings::default()
            },
            pid: Some(9),
            created_at: "2026-12-09T00:00:00Z".into(),
            error: None,
            log_offset: Some(100),
            uffd: None,
        }
    }

    const A: &str = "ins_01JQ7Z0000000000000000000A";
    const B: &str = "ins_01JQ7Z1111111111111111111B";

    /// An instance directory with a record; `live` holds its holder lock (returned).
    fn put(root: &Path, i: Instance, live: bool) -> Option<std::fs::File> {
        let d = root.join(&i.id);
        std::fs::create_dir_all(&d).unwrap();
        let r = Record {
            instance: i,
            holder_pid: 1,
            snapshot_name: Some("lobby".into()),
            clock_offset_ms: 0,
            inject_entropy: true,
        };
        propel_core::fsx::write_json(&d.join(RECORD), &r, 0o644).unwrap();
        live.then(|| {
            propel_core::fsx::lock_file(&d.join(HOLDER_LOCK), false)
                .unwrap()
                .unwrap()
        })
    }

    #[test]
    fn ls_shows_live_instances_and_with_all_the_dead_ones() {
        let d = tempfile::tempdir().unwrap();
        let root = Ctx::for_tests(d.path()).store().instances();
        let r = run_in(d.path(), &["ls"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(r.out.starts_with("No instances."), "{}", r.out);
        let _a = put(&root, inst(A, Some("lobby-1"), InstanceState::Ready), true);
        put(&root, inst(B, None, InstanceState::Ready), false);
        let r = run_in(d.path(), &["ls"]);
        let lines: Vec<&str> = r.out.lines().collect();
        assert_eq!(lines.len(), 2, "{}", r.out);
        assert!(lines[0].starts_with("ID "));
        assert!(
            lines[1].contains(A)
                && lines[1].contains("lobby-1")
                && lines[1].contains("ready")
                && lines[1].contains("hugetlb-2m")
                && lines[1].contains("127.0.0.1:25640"),
            "{}",
            lines[1]
        );
        let r = run_in(d.path(), &["--json", "ls", "--all"]);
        let v: Vec<Instance> = serde_json::from_str(r.out.trim()).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].state, InstanceState::Crashed, "its holder is gone");
        for (snap, n) in [("lobby", 2), ("snp_01JQ7Z0000000000000000000A", 2), ("other", 0)] {
            let r = run_in(d.path(), &["--json", "ls", "--all", "--snapshot", snap]);
            let v: Vec<Instance> = serde_json::from_str(r.out.trim()).unwrap();
            assert_eq!(v.len(), n, "{snap}");
        }
    }

    #[test]
    fn instance_lookup_errors_name_what_is_missing() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_tests(d.path());
        let root = ctx.store().instances();
        assert_eq!(
            crate::instances::find(&ctx, None).unwrap_err().code(),
            ErrorCode::NotFound
        );
        let _a = put(&root, inst(A, Some("x"), InstanceState::Ready), true);
        assert_eq!(
            crate::instances::find(&ctx, None).unwrap().id,
            A,
            "the only live one"
        );
        let _b = put(&root, inst(B, Some("y"), InstanceState::Ready), true);
        let e = crate::instances::find(&ctx, None).unwrap_err();
        assert!(e.to_string().contains("2 instances are running"), "{e}");
        assert_eq!(crate::instances::find(&ctx, Some("y")).unwrap().id, B);
        assert_eq!(
            crate::instances::ping_target(&ctx, "x").unwrap(),
            ["127.0.0.1:25640".parse::<std::net::SocketAddr>().unwrap()]
        );
        // A dead instance has no control channel to exec or read logs through, and its old
        // address may be another instance's now.
        drop(_b);
        let e = crate::instances::ping_target(&ctx, "y").unwrap_err();
        assert_eq!(e.code(), ErrorCode::NotFound);
        assert!(e.to_string().contains("crashed"), "{e}");
        for args in [&["exec", "y", "list"][..], &["logs", "y"]] {
            let r = run_in(d.path(), args);
            assert_eq!(r.code, ErrorCode::NotFound.exit_code(), "{args:?}: {}", r.err);
            assert!(r.err.contains("crashed"), "{}", r.err);
        }
        // The daemon client is M4.
        let r = run_in(d.path(), &["--host", "unix:/tmp/p.sock", "kill", "--all"]);
        assert_eq!(r.code, 8);
        assert!(r.err.contains("(planned: M4)"), "{}", r.err);
    }

    #[test]
    fn kill_resolves_its_targets_before_touching_anything() {
        let d = tempfile::tempdir().unwrap();
        let r = run_in(d.path(), &["kill", "--all"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.out, "No instances to kill.\n");
        let r = run_in(d.path(), &["--json", "kill", "nope", "--ignore-missing"]);
        assert_eq!((r.code, r.out.trim()), (0, "[]"), "{}", r.err);
        let r = run_in(d.path(), &["kill", "nope"]);
        assert_eq!(r.code, ErrorCode::NotFound.exit_code());
        let root = Ctx::for_tests(d.path()).store().instances();
        put(&root, inst(A, None, InstanceState::Ready), false);
        put(&root, inst(B, None, InstanceState::Ready), false);
        let r = run_in(d.path(), &["kill", "--snapshot", "lobby"]);
        // Not root (tests never are), or not Linux: every target is tried, the error reported.
        assert_eq!(r.code, ErrorCode::EnvUnsupported.exit_code(), "{}", r.err);
        assert_eq!(r.out, "", "nothing was killed");
        // With --json, one document: the error.
        let r = run_in(d.path(), &["--json", "kill", "--all"]);
        assert_eq!(r.code, ErrorCode::EnvUnsupported.exit_code());
        assert_eq!(r.out, "", "no list next to the error");
        assert_eq!(json_err(&r).error.code, ErrorCode::EnvUnsupported);
    }

    #[test]
    fn spawn_and_reset_need_linux_and_root() {
        let d = tempfile::tempdir().unwrap();
        for args in [&["spawn", "s"][..], &["reset", "x"]] {
            let r = run_in(d.path(), args);
            assert_eq!(
                r.code,
                ErrorCode::EnvUnsupported.exit_code(),
                "{args:?}: {}",
                r.err
            );
        }
        // Refused before it touches this process (tests are never root).
        let r = run_in(d.path(), &["debug", "hold", "/nonexistent"]);
        assert_eq!(r.code, ErrorCode::EnvUnsupported.exit_code(), "{}", r.err);
    }

    #[test]
    fn human_output_of_a_spawn() {
        let i = inst(A, Some("lobby-1"), InstanceState::Ready);
        let l = crate::instances::spawned_lines(&i);
        assert_eq!(
            l[0],
            format!("{A} (lobby-1) ready on 127.0.0.1:25640 (hugetlb-2m, slot 2)")
        );
        assert!(
            l[1].contains("load→SLP 61.2 ms") && l[1].contains("warm 900 ms"),
            "{}",
            l[1]
        );
        assert_eq!(l[2], "  clock +86400000 ms (2 steps, +3 ms from target)");
        assert_eq!(l[3], "  port 8100 → 127.0.0.1:25641");
        let mut s = inst(A, None, InstanceState::Starting);
        s.clock = None;
        s.timings_ms = Timings::default();
        let l = crate::instances::spawned_lines(&s);
        assert!(l[0].contains("restored (not yet answering) on"), "{}", l[0]);
        assert!(l[1].contains("load→SLP –"), "{}", l[1]);
        assert_eq!(l.len(), 3);
    }

    #[test]
    fn names_and_the_default_snapshot() {
        use crate::instances::instance_name;
        assert_eq!(instance_name(Some("a"), 0, 1).as_deref(), Some("a"));
        assert_eq!(instance_name(Some("a"), 2, 3).as_deref(), Some("a-3"));
        assert_eq!(instance_name(None, 0, 3), None);
        assert_eq!(
            crate::instances::backing_request(crate::cli::MemoryBackingArg::File4k),
            propel_core::backing::BackingRequest::File4k
        );
    }

    #[test]
    fn a_failed_restore_waits_for_capacity_or_retries_a_kvm_entry_failure_once() {
        use crate::instances::next_attempt;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let short = PropelError::CapacityExhausted {
            resource: "hugepages".into(),
            need: 1024,
            available: 0,
            retry_after_s: 5,
        };
        let mut kvm = false;
        // No --wait-capacity: give up at once.
        assert_eq!(next_attempt(&short, now, None, &mut kvm), None);
        // Wait the retry hint, but never past the deadline; none once it passed.
        let far = now + Duration::from_secs(60);
        assert_eq!(
            next_attempt(&short, now, Some(far), &mut kvm),
            Some(Duration::from_secs(5))
        );
        let near = now + Duration::from_secs(2);
        assert_eq!(
            next_attempt(&short, now, Some(near), &mut kvm),
            Some(Duration::from_secs(2))
        );
        assert_eq!(next_attempt(&short, near, Some(near), &mut kvm), None);
        assert!(!kvm);
        // KVM_EXIT_FAIL_ENTRY: once, at once.
        let entry = PropelError::InfraKvmEntryFailed {
            message: "KVM_EXIT_FAIL_ENTRY".into(),
        };
        assert_eq!(next_attempt(&entry, now, None, &mut kvm), Some(Duration::ZERO));
        assert!(kvm);
        assert_eq!(next_attempt(&entry, now, None, &mut kvm), None);
        // Anything else is final.
        let other = PropelError::internal("x");
        assert_eq!(next_attempt(&other, now, Some(far), &mut false), None);
    }
}
