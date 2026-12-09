use super::*;
use propel_core::manifest::Manifest;
use propel_proto::{ErrorBody, ErrorCode};

fn ctx(dir: &Path, root: bool) -> Ctx {
    Ctx {
        is_root: root,
        ..Ctx::for_tests(dir)
    }
}

fn run(dir: &Path, root: bool, args: &[&str]) -> (u8, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let argv = std::iter::once("propel").chain(args.iter().copied());
    let code = crate::run_with(argv, || Ok(ctx(dir, root)), &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

const RECIPE: &str = "[server]\npaper = \"26.3\"\neula = true\n";

#[test]
fn a_valid_recipe_needs_linux_root_and_assets() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("propel.toml"), RECIPE).unwrap();
    let p = d.path().to_str().unwrap();
    for args in [
        &["--json", "build", p][..],
        &[
            "--json",
            "build",
            "--recipe",
            p,
            "--store",
            "memory",
            "--force",
            "--max-age",
            "1d",
        ],
    ] {
        let (code, out, err) = run(d.path(), false, args);
        assert_eq!(code, 8, "{err}");
        assert!(out.is_empty());
        let body: ErrorBody = serde_json::from_str(err.trim()).unwrap();
        assert_eq!(body.error.code, ErrorCode::EnvUnsupported);
        let want = if cfg!(target_os = "linux") {
            "needs root"
        } else {
            "needs Linux"
        };
        assert!(body.error.message.contains(want), "{}", body.error.message);
    }
    if cfg!(target_os = "linux") {
        let (_, _, err) = run(d.path(), false, &["build", p, "--force"]);
        assert!(err.contains(&format!("sudo propel build {p} --force")), "{err}");
    }
    if cfg!(target_os = "linux") {
        let (code, _, err) = run(d.path(), true, &["build", p]);
        assert_eq!(code, 8);
        assert!(
            err.contains("no runtime assets") && err.contains("sudo propel setup"),
            "{err}"
        );
    }
    // The positional and the flag are the same argument.
    let (code, _, err) = run(d.path(), false, &["build", p, "--recipe", p]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("cannot be used with"), "{err}");
}

#[test]
fn recipe_errors_come_first() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().to_str().unwrap();
    for (text, needle) in [
        ("[server]\npaper = \"26.3\"\n", "eula"),
        ("[server]\npaper = \"26.3\"\neula = false\n", "eula"),
        ("[server]\npaper = \"26.3#x\"\neula = true\n", "26.3#x"),
    ] {
        std::fs::write(d.path().join("propel.toml"), text).unwrap();
        let (code, _, err) = run(d.path(), true, &["build", p]);
        assert_eq!(code, 2, "{text}: {err}");
        assert!(err.contains("recipe_invalid") && err.contains(needle), "{err}");
    }
    std::fs::write(d.path().join("propel.toml"), RECIPE).unwrap();
    let (code, _, err) = run(d.path(), true, &["build", p, "--name", "snp_x"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("snp_"), "{err}");
    // A corrupt lock is a recipe error naming propel.lock.
    std::fs::write(d.path().join(LOCK_FILE), "not = [valid").unwrap();
    let (code, _, err) = run(d.path(), true, &["build", p]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains(LOCK_FILE), "{err}");
}

#[test]
fn locks_round_trip_and_keep_the_directory_owner() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join(LOCK_FILE);
    assert!(read_lock(&p).unwrap().is_none());
    let lock = Lock {
        version: propel_core::lock::LOCK_VERSION,
        recipe_hash: propel_core::digest::Digest([7; 32]),
        server: propel_core::lock::LockedServer {
            kind: propel_core::recipe::ServerType::Paper,
            version: "26.3".into(),
            build: 273,
            url: "https://fill-data.papermc.io/v1/objects/x/paper-26.3-273.jar".into(),
            sha256: propel_core::digest::Sha256Hex([1; 32]),
        },
        plugins: vec![],
        files: vec![],
        world: None,
    };
    assert_eq!(
        write_lock(&p, &lock).unwrap(),
        None,
        "no chown needed, no warning"
    );
    assert_eq!(read_lock(&p).unwrap(), Some(lock));
    use std::os::unix::fs::MetadataExt;
    let (dir, file) = (
        std::fs::metadata(d.path()).unwrap(),
        std::fs::metadata(&p).unwrap(),
    );
    assert_eq!((file.uid(), file.gid()), (dir.uid(), dir.gid()));
    // A directory as the lock path is an I/O error, not "no lock".
    std::fs::remove_file(&p).unwrap();
    std::fs::create_dir(&p).unwrap();
    assert!(read_lock(&p).is_err());
}

#[test]
fn the_summary_reads_well() {
    let golden = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../propel-core/tests/golden/manifest-v1.json"
    ))
    .unwrap();
    let mut m = Manifest::from_json(&golden).unwrap();
    let v = summary(&m, false, Some(Path::new("proj/propel.lock")), true);
    assert_eq!(v[0], format!("Built {} (lp-demo)", m.id));
    assert_eq!(v[1], "  bake 24.1 s  ·  boot→ready 14.7 s  ·  snapshot path –");
    assert!(
        v[2].starts_with("  memory 2048 MiB (1360 MiB non-zero)  ·  hot hugetlbfs /run/propel/hugetlbfs/"),
        "{}",
        v[2]
    );
    let quiet = summary(&m, false, None, false);
    assert_eq!(
        quiet[2],
        "  memory 2048 MiB (1360 MiB non-zero)  ·  hot hugetlbfs"
    );
    assert_eq!(v[3], "  disk tier ready · 522 MiB (propel.chunks/v1)");
    assert_eq!(v[4], "Wrote proj/propel.lock");
    m.stats.remove("bake_ms");
    m.artifacts.mem.tiers.disk = None;
    m.artifacts.mem.tiers.hot = None;
    let v = summary(&m, false, None, false);
    assert!(v[1].starts_with("  bake cached"), "{}", v[1]);
    assert!(v[2].ends_with("hot none"), "{}", v[2]);
    assert_eq!(v[3], "  disk tier none (--store memory: lost on reboot)");
    m.name = None;
    let v = summary(&m, true, None, false);
    assert_eq!(v[0], format!("{} is up to date (cached; --force rebuilds)", m.id));
    assert_eq!(v.len(), 3);
}

fn args(argv: &[&str]) -> BuildArgs {
    use clap::Parser as _;
    match crate::cli::Cli::try_parse_from(
        std::iter::once("propel")
            .chain(["build"])
            .chain(argv.iter().copied()),
    )
    .unwrap()
    .cmd
    {
        crate::cli::Cmd::Build(a) => a,
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_command_line_maps_onto_build_options() {
    let o = options(&args(&[]));
    assert_eq!(o, propel_core::build::BuildOptions::default());
    let o = options(&args(&[
        "--name",
        "lp",
        "--store",
        "memory",
        "--force",
        "--locked",
        "--max-age",
        "90m",
    ]));
    assert_eq!(
        o,
        propel_core::build::BuildOptions {
            name: Some("lp".into()),
            store: propel_proto::api::Store::Memory,
            force: true,
            locked: true,
            max_age_s: Some(5400),
        }
    );
}

#[test]
fn the_sudo_remedy_repeats_the_command() {
    assert_eq!(sudo_command(&args(&[])), "sudo propel build");
    assert_eq!(
        sudo_command(&args(&[
            "my dir/propel.toml",
            "--name",
            "lp",
            "--store",
            "memory",
            "--force",
            "--locked",
            "--max-age",
            "1d",
        ])),
        "sudo propel build 'my dir/propel.toml' --name lp --locked --force --store memory --max-age 1d"
    );
    assert_eq!(
        sudo_command(&args(&["--recipe", "it's.toml"])),
        r"sudo propel build 'it'\''s.toml'"
    );
}
