use super::*;
use crate::digest::Sha256Hex;

const H: &str = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364";

/// Spec §5.3 example, verbatim except the `"…"` placeholder digest.
pub(crate) fn spec_example() -> String {
    format!(
        r#"schema = 1
name   = "lp-demo"                          # default snapshot name

[server]
type    = "paper@26.3#273"                  # v0.1: paper only; "paper@26.3" = the newest stable build (propel.lock records it)
sha256  = "{H}"   # optional; enforced if present
eula    = true                              # REQUIRED: explicit Mojang EULA acceptance; never implied

[server.properties]                         # merged over Propel defaults: online-mode=false, white-list=false
"online-mode" = false                       # (Paper 26.3 ships white-list=true [H]), enable-rcon=false
"view-distance" = 6

[[plugins]]
source  = "modrinth"                        # modrinth | url | path   (hangar → v0.2)
project = "luckperms"
version = "5.5.71"                          # exact version number; resolved to file url + sha512 via Modrinth v2
[[plugins]]
source = "url"
url    = "https://example.org/Foo-1.2.jar"
sha256 = "{H}"                                # required for url sources
[[plugins]]
source = "path"
path   = "build/libs/my-plugin.jar"         # single .jar OR a plugins/ directory (all *.jar); uploaded as blobs

[[files]]                                   # copied into the server dir BEFORE bake (plugins keep them)
src  = "test/LuckPerms/config.yml"
dest = "plugins/LuckPerms/config.yml"

[world]                                     # optional
path = "fixtures/world"                     # dir → deterministic tar blob → extracted as <level-name>/

[vm]
memory_mib = 2048
vcpus      = 2
run_mib    = 768                            # guest /run tmpfs cap (overlay upper + logs)
tmp_mib    = 256

[java]
heap = "1G"                                 # default memory_mib/2 → -Xms=-Xmx
args = []                                   # validated (§4.2)

[network]
ports  = [8123]                             # extra guest ports exposed (≤ 19)
egress = "none"                             # none | nat
dns    = ["1.1.1.1"]                        # used only when egress = "nat"

[snapshot]
ready    = "slp"                            # "slp" | "log:<regex>"; both also require Paper's "Done (" line
warmup   = [ {{ line = "lp creategroup base", expect = "successfully created", timeout = "10s" }} ]
settle   = "3s"                             # the default
warmup_join = true                          # default unless online-mode or white-list: one offline join, then its files are removed
prep     = true                             # GC.run + drop_caches before pause (needs init_on_free=1)
max_age  = "7d"
debug_exec = true
"#
    )
}

pub(crate) fn minimal() -> &'static str {
    "schema = 1\n[server]\ntype = \"paper@26.3\"\neula = true\n"
}

#[test]
fn parses_the_spec_example() {
    let r = Recipe::from_toml(&spec_example(), Some("propel.toml")).unwrap();
    r.validate_for_build(None).unwrap();
    assert_eq!(r.name.as_deref(), Some("lp-demo"));
    assert_eq!(r.server.build(), Some(&Build::Number(273)));
    assert_eq!(
        (r.server.kind.as_str(), r.server.version().unwrap()),
        ("paper", "26.3")
    );
    assert_eq!(r.server.type_spec(), "paper@26.3#273");
    assert_eq!(r.snapshot.warmup_join, Some(true));
    assert!(r.warmup_join());
    assert_eq!(r.server.sha256, Some(H.parse().unwrap()));
    assert_eq!(r.server.properties["view-distance"], PropertyValue::Int(6));
    assert_eq!(r.server.properties["online-mode"], PropertyValue::Bool(false));
    assert_eq!(
        r.plugins,
        vec![
            Plugin::Modrinth {
                project: "luckperms".into(),
                version: "5.5.71".into()
            },
            Plugin::Url {
                url: "https://example.org/Foo-1.2.jar".into(),
                sha256: H.parse().unwrap()
            },
            Plugin::Path {
                path: "build/libs/my-plugin.jar".into()
            },
        ]
    );
    assert_eq!(
        r.world,
        Some(World {
            path: "fixtures/world".into()
        })
    );
    assert_eq!(r.java.heap, Some(MemSize { mib: 1024 }));
    assert_eq!(r.network.ports, vec![8123]);
    assert_eq!(
        r.snapshot.warmup[0].expect.as_deref(),
        Some("successfully created")
    );
    assert_eq!(r.snapshot.settle.as_millis(), 3_000);
    assert_eq!(r.snapshot.max_age.as_secs(), 604_800);
}

#[test]
fn defaults_apply_to_a_minimal_recipe() {
    let r = Recipe::from_toml(minimal(), None).unwrap();
    r.validate_for_build(None).unwrap();
    assert_eq!(
        r.vm,
        Vm {
            memory_mib: 2048,
            vcpus: 2,
            run_mib: 768,
            tmp_mib: 256
        }
    );
    assert_eq!(r.heap_mib(), 1024);
    assert_eq!(r.network, Network::default());
    assert_eq!(r.network.egress, Egress::None);
    assert_eq!(r.snapshot, SnapshotSpec::default());
    assert_eq!(r.snapshot.ready, ReadyCondition::Slp);
    assert!(r.snapshot.prep && r.snapshot.debug_exec);
    assert_eq!(r.snapshot.settle.as_secs(), DEFAULT_SETTLE_SECS);
    assert_eq!(r.snapshot.warmup_join, None);
    assert!(r.warmup_join() && !r.online_mode());
}

#[test]
fn round_trips_through_toml() {
    for text in [spec_example(), minimal().to_owned()] {
        let r = Recipe::from_toml(&text, None).unwrap();
        let again = Recipe::from_toml(&r.to_toml(), None).unwrap();
        assert_eq!(again, r);
        // Serialising is a fixed point.
        assert_eq!(again.to_toml(), r.to_toml());
    }
}

#[test]
fn round_trips_through_json_for_the_api() {
    let r = Recipe::from_toml(&spec_example(), None).unwrap();
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["server"]["type"], serde_json::json!("paper@26.3#273"));
    assert_eq!(json["snapshot"]["max_age"], serde_json::json!("7d"));
    assert_eq!(serde_json::from_value::<Recipe>(json).unwrap(), r);
}

#[test]
fn unknown_keys_are_rejected_everywhere() {
    let cases = [
        ("bogus = 1\n", "top level"),
        ("[server]\nbogus = 1\n", "server"),
        ("[vm]\nmemory = 1\n", "vm"),
        ("[java]\nheap_size = \"1G\"\n", "java"),
        ("[network]\nport = [1]\n", "network"),
        ("[snapshot]\nsettel = \"1s\"\n", "snapshot"),
        (
            "[[plugins]]\nsource = \"path\"\npath = \"a.jar\"\nsha256 = \"x\"\n",
            "plugin",
        ),
        ("[[files]]\nsrc = \"a\"\ndest = \"b\"\nmode = 1\n", "files"),
        ("[world]\npath = \"w\"\nseed = 1\n", "world"),
        ("[[snapshot.warmup]]\nline = \"x\"\nwait = \"1s\"\n", "warmup"),
    ];
    for (extra, what) in cases {
        let text = merge(minimal(), extra);
        let e = Recipe::from_toml(&text, Some("p.toml")).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid, "{what}");
        assert!(e.to_string().contains("p.toml"), "{what}: {e}");
    }
}

/// Appends `extra` tables to a recipe; a `[server]` fragment is spliced into the existing table.
fn merge(base: &str, extra: &str) -> String {
    match extra.strip_prefix("[server]\n") {
        Some(rest) => base.replacen("[server]\n", &format!("[server]\n{rest}"), 1),
        None if extra.contains('[') => format!("{base}{extra}"),
        None => format!("{extra}{base}"),
    }
}

#[test]
fn rejects_wrong_types_and_values_at_parse_time() {
    for (from, to) in [
        ("\"paper@26.3\"", "\"paper@26.3#latest\""),
        ("\"paper@26.3\"", "\"paper@26.3#-1\""),
        ("\"paper@26.3\"", "\"paper@26.3#4294967296\""),
        ("\"paper@26.3\"", "\"paper@26.3#1.5\""),
        ("\"paper@26.3\"", "[\"paper@26.3\"]"),
        ("eula = true", "eula = \"yes\""),
        ("eula = true\n", ""),
    ] {
        let text = minimal().replace(from, to);
        assert!(Recipe::from_toml(&text, None).is_err(), "{to}");
    }
    for extra in [
        "[java]\nheap = \"1T\"\n",
        "[java]\nheap = \"0G\"\n",
        "[java]\nheap = \"G\"\n",
        "[java]\nheap = \"99999999G\"\n",
        "[snapshot]\nready = \"tcp\"\n",
        "[snapshot]\nready = \"log:\"\n",
        "[snapshot]\nsettle = \"soon\"\n",
        "[[plugins]]\nsource = \"hangar\"\nproject = \"x\"\n",
        "[[plugins]]\nsource = \"url\"\nurl = \"https://x/y.jar\"\n",
        "[[plugins]]\nsource = \"url\"\nurl = \"https://x/y.jar\"\nsha256 = \"…\"\n",
        "[server.properties]\nratio = 1.5\n",
    ] {
        assert!(
            Recipe::from_toml(&merge(minimal(), extra), None).is_err(),
            "{extra}"
        );
    }
}

/// Server types and egress modes are open vocabularies (a v0.2 manifest may carry new ones), so
/// an unknown value parses and is then refused by validation, by name.
#[test]
fn unknown_vocabulary_parses_but_fails_validation() {
    for (text, want) in [
        (
            minimal().replace("type = \"paper@26.3\"", "type = \"forge@1.21\""),
            "server.type: unknown",
        ),
        (
            merge(minimal(), "[network]\negress = \"bridge\"\n"),
            "network.egress: unknown",
        ),
    ] {
        let r = Recipe::from_toml(&text, None).unwrap();
        let e = r.validate(None).unwrap_err();
        assert!(e.to_string().contains(want), "want {want:?} in {e}");
    }
}

#[test]
fn validation_reports_every_problem() {
    let base = minimal()
        .replace("schema = 1", "schema = 2")
        .replace("eula = true", "eula = false");
    let text = merge(
        &format!("name = \"Bad Name\"\n{base}"),
        r#"[[plugins]]
source = "modrinth"
project = ""
version = "1"
[[plugins]]
source = "url"
url = "ftp://x/y.jar"
sha256 = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364"
[[plugins]]
source = "path"
path = " "
[[files]]
src = ""
dest = "../escape"
[[files]]
src = "a"
dest = "same"
[[files]]
src = "b"
dest = "same"
[world]
path = ""
[vm]
memory_mib = 511
vcpus = 0
run_mib = 1
tmp_mib = 1
[java]
heap = "1G"
args = ["-XX:+UseZGC", "-XX:+AlwaysPreTouch", "-XX:G1PeriodicGCInterval=1000", "-Xmx2G", "-javaagent:/x/propel-guard-agent.jar", "-Djava.security.properties=/x", "-XX:+UseParallelGC", "-Dok=1"]
[network]
ports = [25565, 0, 8123, 8123]
dns = ["dns.google"]
[snapshot]
ready = "log:("
settle = "0s"
max_age = "30s"
[[snapshot.warmup]]
line = ""
expect = "("
timeout = "0s"
"#,
    );
    let r = Recipe::from_toml(&text, None).unwrap();
    let Err(PropelError::RecipeInvalid { problems, .. }) = r.validate_for_build(Some("x")) else {
        panic!()
    };
    let expect = [
        "server.eula: must be true",
        "schema: must be 1, got 2",
        "name: \"Bad Name\" must match",
        "plugins[0]: modrinth needs project",
        "plugins[1].url: must be http(s)",
        "plugins[2].path: must not be empty",
        "files[0].src: must not be empty",
        "files[0].dest: must be a relative path",
        "files[2].dest: duplicate \"same\"",
        "world.path: must not be empty",
        "vm.memory_mib",
        "vm.vcpus",
        "vm.run_mib",
        "vm.tmp_mib",
        "java.heap: 1024 must be smaller than vm.memory_mib (511 MiB)",
        "java.args[0] \"-XX:+UseZGC\"",
        "java.args[1] \"-XX:+AlwaysPreTouch\"",
        "java.args[2] \"-XX:G1PeriodicGCInterval=1000\"",
        "java.args[3] \"-Xmx2G\"",
        "java.args[4]",
        "java.args[5]",
        "java.args[6] \"-XX:+UseParallelGC\"",
        "network.ports: 25565 is not allowed",
        "network.ports: 0 is not allowed",
        "network.ports: duplicate 8123",
        "network.dns: \"dns.google\" is not an IP address",
        "snapshot.ready: invalid regex",
        "snapshot.warmup[0].line",
        "snapshot.warmup[0].expect: invalid regex",
        "snapshot.warmup[0].timeout: must be > 0",
        "snapshot.max_age: must be ≥ 1m",
    ];
    for e in expect {
        assert!(
            problems.iter().any(|p| p.starts_with(e)),
            "missing {e:?} in {problems:#?}"
        );
    }
    assert_eq!(problems.len(), expect.len(), "{problems:#?}");
}

#[test]
fn port_and_heap_limits() {
    let ports: Vec<String> = (1..=20).map(|p| (8000 + p).to_string()).collect();
    let text = merge(minimal(), &format!("[network]\nports = [{}]\n", ports.join(",")));
    let e = Recipe::from_toml(&text, None)
        .unwrap()
        .validate(None)
        .unwrap_err();
    assert!(e.to_string().contains("at most 19 extra ports"));
    let ok = merge(
        minimal(),
        &format!("[network]\nports = [{}]\n", ports[..19].join(",")),
    );
    Recipe::from_toml(&ok, None).unwrap().validate(None).unwrap();
    let heap = merge(minimal(), "[java]\nheap = \"1536M\"\n");
    let r = Recipe::from_toml(&heap, None).unwrap();
    assert_eq!(r.heap_mib(), 1536);
    assert_eq!(r.java.heap.unwrap().to_string(), "1536M");
    assert_eq!("2g".parse::<MemSize>().unwrap().to_string(), "2G");
    assert_eq!("512m".parse::<MemSize>().unwrap().mib, 512);
    assert!("1024".parse::<MemSize>().is_err());
    assert!("".parse::<MemSize>().is_err());
}

#[test]
fn a_java_arg_that_is_not_an_option_is_refused() {
    // `java <args> -jar paper.jar` would read any of these as the main class.
    for a in ["", " ", "nogui", " -Dx=1", "\t-Xss1M"] {
        let why = crate::recipe::java_arg_problem(a).unwrap_or_else(|| panic!("{a:?} passed"));
        assert!(why.starts_with("not a JVM option"), "{a:?}: {why}");
    }
    let text = merge(minimal(), "[java]\nargs = [\"-Dok=1\", \"\"]\n");
    let e = Recipe::from_toml(&text, None)
        .unwrap()
        .validate(None)
        .unwrap_err();
    assert!(
        e.to_string().contains("java.args[1] \"\": not a JVM option"),
        "{e}"
    );
    // Options pass, and trailing whitespace still meets the rules (trimmed).
    for a in ["-Dok=1", "-XX:+UseG1GC", "-Xss1M"] {
        assert_eq!(crate::recipe::java_arg_problem(a), None, "{a}");
    }
    assert!(crate::recipe::java_arg_problem("-Xmx2G ").is_some());
    assert!(crate::boot::check_java_args(&["x".into()]).is_err());
}

#[test]
fn ready_log_condition_and_properties_display() {
    let text = merge(minimal(), "[snapshot]\nready = \"log:Done \\\\(\"\n");
    let r = Recipe::from_toml(&text, None).unwrap();
    assert_eq!(r.snapshot.ready, ReadyCondition::Log("Done \\(".into()));
    assert_eq!(r.snapshot.ready.to_string(), "log:Done \\(");
    r.validate(None).unwrap();
    assert_eq!(PropertyValue::Bool(true).to_string(), "true");
    assert_eq!(PropertyValue::Int(-3).to_string(), "-3");
    assert_eq!(PropertyValue::String("x y".into()).to_string(), "x y");
}

#[test]
fn eula_false_alone_is_reported_alone() {
    let r = Recipe::from_toml(&minimal().replace("eula = true", "eula = false"), None).unwrap();
    r.validate(None).unwrap();
    let Err(PropelError::RecipeInvalid { problems, path }) = r.validate_for_build(Some("propel.toml")) else {
        panic!()
    };
    assert_eq!(problems.len(), 1);
    assert_eq!(path.as_deref(), Some("propel.toml"));
}

#[test]
fn server_type_strings_parse_strictly() {
    let ok = |s: &str| parse_server_type(s).unwrap();
    assert_eq!(
        ok("paper@26.3"),
        (ServerType::Paper, "26.3".into(), Build::LatestStable)
    );
    assert_eq!(
        ok("paper@26.3#273"),
        (ServerType::Paper, "26.3".into(), Build::Number(273))
    );
    assert_eq!(ok("paper@1.21.11-rc3#7").1, "1.21.11-rc3");
    // Another software parses (validation names it); so does an odd version.
    assert_eq!(ok("forge@1.21").0, ServerType::Other("forge".into()));
    assert_eq!(ok("folia@26.3").0, ServerType::Folia);
    assert_eq!(ok("fabric@26.3+0.20.1").2, Build::Loader("0.20.1".into()));
    assert_eq!(ok("paper@26@3").1, "26@3");
    for (s, needle) in [
        ("paper", "\"paper\" needs a version: type = \"paper@<version>\""),
        ("26.3", "expected <software>@<version>[#<build>]"),
        ("", "expected <software>@<version>[#<build>]"),
        ("@26.3", "the server software is missing"),
        ("paper@", "the version is missing"),
        ("paper@#273", "the version is missing"),
        ("paper@26.3#", "must be a number ≥ 1"),
        ("paper@26.3#0", "must be a number ≥ 1"),
        ("paper@26.3#+273", "must be a number ≥ 1"),
        ("paper@26.3#x", "must be a number ≥ 1"),
        ("paper@26.3#99999999999", "must be a number ≥ 1"),
    ] {
        let e = parse_server_type(s).unwrap_err();
        assert!(e.starts_with("server.type: "), "{s:?}: {e}");
        assert!(e.contains(needle), "{s:?}: {e}");
    }
    // A type string survives the round trip through TOML and JSON.
    for spec in ["paper@26.3", "paper@26.3#273"] {
        let r = Recipe::from_toml(&format!("[server]\ntype = \"{spec}\"\neula = true\n"), None).unwrap();
        assert_eq!(r.server.type_spec(), spec);
        assert!(
            r.to_toml().contains(&format!("type = \"{spec}\"")),
            "{}",
            r.to_toml()
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["server"]["type"], spec);
        assert_eq!(serde_json::from_value::<Recipe>(json).unwrap(), r);
    }
}

#[test]
fn the_pre_v0_1_server_keys_are_refused_with_their_replacement() {
    for (server, fix) in [
        ("paper = \"26.3\"", "type = \"paper@26.3\""),
        ("paper = \"26.3#273\"", "type = \"paper@26.3#273\""),
        (
            "paper = 26",
            "type = \"paper@<version>\" (or \"paper@<version>#<build>\")",
        ),
        (
            "type = \"paper\"\nversion = \"26.3\"\nbuild = 273",
            "type = \"paper@26.3#273\"",
        ),
        (
            "type = \"paper\"\nversion = \"26.3\"\nbuild = \"latest-stable\"",
            "type = \"paper@26.3\"",
        ),
        ("version = \"26.3\"", "type = \"paper@26.3\""),
        (
            "type = \"paper@26.3\"\nversion = \"26.4\"",
            "type = \"paper@26.4\"",
        ),
        ("type = \"paper@26.3\"\nbuild = 7", "type = \"paper@<version>\""),
    ] {
        let text = format!("[server]\n{server}\neula = true\n");
        let e = Recipe::from_toml(&text, Some("propel.toml")).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
        let s = e.to_string();
        assert!(
            s.contains("no longer supported; the server is one string now"),
            "{text}: {s}"
        );
        assert!(s.contains(fix), "{text}: want {fix}: {s}");
    }
    // Every legacy key is named.
    let e = Recipe::from_toml(
        "[server]\npaper = \"26.3\"\nversion = \"1\"\nbuild = 2\neula = true\n",
        None,
    )
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("server.paper, server.version, server.build: no longer supported"),
        "{e}"
    );
}

#[test]
fn an_unknown_software_or_a_bad_version_is_a_validation_problem() {
    let r = Recipe::from_toml("[server]\ntype = \"forge@1.21\"\neula = true\n", None).unwrap();
    let e = r.validate(None).unwrap_err().to_string();
    assert!(
        e.contains(
            "server.type: unknown server software \"forge\" (supported: paper, folia, purpur, \
             fabric, velocity, vanilla)"
        ),
        "{e}"
    );
    let r = Recipe::from_toml("[server]\ntype = \"paper@26/3\"\neula = true\n", None).unwrap();
    let e = r.validate(None).unwrap_err().to_string();
    assert!(
        e.contains("server.type: \"26/3\" is not a Paper version (e.g. \"paper@26.3\")"),
        "{e}"
    );
    let e = Recipe::from_toml("[server]\ntype = 26\neula = true\n", None).unwrap_err();
    assert!(e.to_string().contains("expected a string"), "{e}");
}

#[test]
fn warmup_join_defaults_from_online_mode_and_the_white_list() {
    let r = |props: &str, snap: &str| {
        Recipe::from_toml(
            &format!("[server]\ntype = \"paper@26.3\"\neula = true\n[server.properties]\n{props}\n[snapshot]\n{snap}\n"),
            None,
        )
        .unwrap()
    };
    for (props, snap, want) in [
        ("", "", true),
        ("\"online-mode\" = false", "", true),
        ("\"online-mode\" = true", "", false),
        ("\"online-mode\" = \"TRUE\"", "", false),
        ("\"online-mode\" = \"no\"", "", true),
        // Java's Properties drops the whitespace after `=`, but keeps what trails the value.
        ("\"online-mode\" = \" \\ttrue\"", "", false),
        ("\"online-mode\" = \"true \"", "", true),
        ("\"online-mode\" = 1", "", true),
        ("\"white-list\" = true", "", false),
        ("\"white-list\" = true", "warmup_join = true", true),
        ("", "warmup_join = false", false),
    ] {
        let rec = r(props, snap);
        assert_eq!(rec.warmup_join(), want, "{props} / {snap}");
        rec.validate_for_build(None).unwrap();
    }
    let e = r("\"online-mode\" = true", "warmup_join = true")
        .validate_for_build(None)
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("snapshot.warmup_join: the warmup join is an offline login"),
        "{e}"
    );
    // Off explicitly with online mode is fine.
    r("\"online-mode\" = true", "warmup_join = false")
        .validate_for_build(None)
        .unwrap();
    assert!(property_on(&BTreeMap::new(), "x", true));
}

#[test]
fn names() {
    for ok in ["a", "lp-demo", "0", "a.b_c-d", &"a".repeat(63)] {
        validate_name(ok).unwrap();
    }
    for bad in ["", "-a", ".a", "_a", "A", "a b", "a/b", "ü", &"a".repeat(64)] {
        assert!(validate_name(bad).is_err(), "{bad}");
    }
}

#[test]
fn path_plugins_accept_a_jar_or_a_directory_of_jars() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    std::fs::create_dir_all(base.join("build/libs/nested")).unwrap();
    std::fs::write(base.join("build/libs/b-plugin.jar"), b"b").unwrap();
    std::fs::write(base.join("build/libs/a-plugin.JAR"), b"a").unwrap();
    std::fs::write(base.join("build/libs/readme.txt"), b"x").unwrap();
    std::fs::write(base.join("build/libs/nested/c.jar"), b"c").unwrap();
    std::fs::create_dir(base.join("build/libs/dir.jar")).unwrap();
    std::fs::create_dir(base.join("empty")).unwrap();
    // Links out of the recipe directory: a jar, and a jar inside a linked-to directory.
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("x.jar"), b"x").unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("x.jar"), base.join("link")).unwrap();
    std::fs::create_dir(base.join("libs-link")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("x.jar"), base.join("libs-link/x.jar")).unwrap();

    let one = expand_path_plugin(base, "build/libs/b-plugin.jar", None).unwrap();
    assert_eq!(one, vec![base.join("build/libs/b-plugin.jar")]);

    let all = expand_path_plugin(base, "build/libs", None).unwrap();
    assert_eq!(
        all,
        vec![
            base.join("build/libs/a-plugin.JAR"),
            base.join("build/libs/b-plugin.jar")
        ]
    );

    for (p, needle) in [
        ("build/libs/readme.txt", "not a .jar file"),
        ("empty", "contains no .jar files"),
        ("missing", "plugins path: \"missing\": No such file"),
        ("../outside", "inside the recipe directory"),
        ("/etc", "inside the recipe directory"),
        ("link", "through a symlink"),
        ("libs-link", "through a symlink"),
    ] {
        let e = expand_path_plugin(base, p, Some("x/propel.toml")).unwrap_err();
        assert!(e.to_string().starts_with("invalid recipe x/propel.toml: "), "{e}");
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
        assert!(e.to_string().contains(needle), "{p}: {e}");
    }
    let _ = Sha256Hex::of(b"");
}

#[test]
fn warmup_timeout_defaults_to_ten_seconds() {
    let text = merge(minimal(), "[[snapshot.warmup]]\nline = \"list\"\n");
    let r = Recipe::from_toml(&text, None).unwrap();
    assert_eq!(r.snapshot.warmup[0].timeout.as_millis(), 10_000);
    assert_eq!(r.snapshot.warmup[0].expect, None);
}

#[test]
fn the_server_port_is_propels() {
    let text = merge(minimal(), "[server.properties]\nserver-port = 25566\n");
    let r = Recipe::from_toml(&text, None).unwrap();
    let e = r.validate(None).unwrap_err().to_string();
    assert!(
        e.contains("server.properties.server-port: the game port is always 25565"),
        "{e}"
    );
}

#[test]
fn port_problems_are_shared_with_ad_hoc_boots() {
    assert!(port_problems(&[8123, 8124]).is_empty());
    assert_eq!(
        port_problems(&[0, 25565, 7, 7]),
        [
            "0 is not allowed (the game port is always exposed)",
            "25565 is not allowed (the game port is always exposed)",
            "duplicate 7",
        ]
    );
    let many: Vec<u16> = (1..=20).collect();
    assert_eq!(port_problems(&many), ["at most 19 extra ports"]);
}

#[test]
fn the_three_line_shorthand_is_the_minimal_recipe() {
    let short = "[server]\ntype = \"paper@26.3\"\neula  = true\n";
    let r = Recipe::from_toml(short, None).unwrap();
    assert_eq!(r, Recipe::from_toml(minimal(), None).unwrap());
    r.validate_for_build(None).unwrap();
    let pinned = Recipe::from_toml("[server]\ntype = \"paper@26.3#273\"\neula = true\n", None).unwrap();
    assert_eq!(pinned.server.build(), Some(&Build::Number(273)));
    assert_eq!(pinned.server.version(), Some("26.3"));
    assert_eq!(pinned.server.kind, ServerType::Paper);
    assert_eq!(pinned.schema, RECIPE_SCHEMA, "schema defaults to 1");
}

#[test]
fn plugin_strings_expand_to_full_entries_under_server_or_top_level() {
    let want = vec![
        Plugin::Path {
            path: "./plugins".into(),
        },
        Plugin::Modrinth {
            project: "luckperms".into(),
            version: "5.5.71".into(),
        },
        Plugin::Path {
            path: "build/libs/x.jar".into(),
        },
    ];
    let list = r#"["./plugins", "modrinth:luckperms@5.5.71", "build/libs/x.jar"]"#;
    let under_server = format!("[server]\ntype = \"paper@26.3\"\neula = true\nplugins = {list}\n");
    let top = format!("plugins = {list}\n[server]\ntype = \"paper@26.3\"\neula = true\n");
    for text in [under_server, top] {
        let r = Recipe::from_toml(&text, None).unwrap();
        assert_eq!(r.plugins, want, "{text}");
    }
    // Strings and tables mix in one top-level array, and the full spelling is untouched.
    let mixed = Recipe::from_toml(
        &format!(
            "plugins = [\"a.jar\", {{ source = \"url\", url = \"https://e.org/f.jar\", sha256 = \"{H}\" }}]\n{}",
            minimal()
        ),
        None,
    )
    .unwrap();
    assert_eq!(mixed.plugins.len(), 2);
    assert!(matches!(mixed.plugins[1], Plugin::Url { .. }));
}

#[test]
fn plugin_shorthand_and_full_spelling_hash_identically() {
    use crate::resolved::{Resolution, ResolvedFile, ResolvedRecipe};
    let short =
        "[server]\ntype = \"paper@26.3#273\"\neula = true\nplugins = [\"modrinth:luckperms@5.5.71\"]\n";
    let full = "schema = 1\n[server]\ntype = \"paper@26.3#273\"\neula = true\n\
                [[plugins]]\nsource = \"modrinth\"\nproject = \"luckperms\"\nversion = \"5.5.71\"\n";
    let res = Resolution {
        plugins: vec![ResolvedFile {
            dest: "plugins/LuckPerms-Bukkit-5.5.71.jar".into(),
            sha256: H.parse().unwrap(),
        }],
        ..Resolution::paper(273, H.parse().unwrap())
    };
    let h = |t: &str| {
        ResolvedRecipe::new(&Recipe::from_toml(t, None).unwrap(), &res)
            .unwrap()
            .recipe_hash()
    };
    assert_eq!(h(short), h(full));
}

#[test]
fn a_missing_eula_is_refused_with_the_fix() {
    for text in [
        "[server]\ntype = \"paper@26.3\"\n",
        "schema = 1\n[server]\ntype = \"paper@26.3#1\"\n",
    ] {
        let e = Recipe::from_toml(text, Some("x/propel.toml")).unwrap_err();
        let s = e.to_string();
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
        assert!(
            s.contains("server.eula: missing") && s.contains("eula = true"),
            "{s}"
        );
        assert!(s.contains("x/propel.toml"), "{s}");
    }
    let e = Recipe::from_toml("[server]\ntype = \"paper@26.3\"\neula = false\n", None)
        .unwrap()
        .validate_for_build(None)
        .unwrap_err();
    assert!(e.to_string().contains(EULA_FALSE), "{e}");
}

#[test]
fn bad_shorthand_is_reported_all_at_once() {
    let e = Recipe::from_toml(
        "plugins = [\"x.jar\"]\n[server]\npaper = \"26.3#x\"\neula = true\nplugins = [\"modrinth:lp\", \"https://e.org/a.jar\", \"\"]\n",
        None,
    )
    .unwrap_err();
    let PropelError::RecipeInvalid { problems, .. } = &e else {
        panic!("{e:?}")
    };
    let all = problems.join("\n");
    for needle in [
        "server.paper: no longer supported",
        "given both under [server] and at the top level",
    ] {
        assert!(all.contains(needle), "{needle}: {all}");
    }
    let cases = [
        ("[server]\ntype = \"paper@26.3#0\"\neula = true\n", "≥ 1"),
        (
            "[server]\ntype = \"paper@#5\"\neula = true\n",
            "the version is missing",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = \"x\"\n",
            "plugins: must be a list",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = [\"modrinth:lp@\"]\n",
            "modrinth:<project>@<exact version>",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = [\"http://e.org/a.jar\"]\n",
            "needs its sha256",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = [\" \"]\n",
            "is empty",
        ),
        // A plugin-shorthand recipe still rejects unknown keys (after the rewrite, without spans).
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\ntypo = 1\nplugins = [\"a.jar\"]\n",
            "unknown field `typo`",
        ),
    ];
    for (text, needle) in cases {
        let e = Recipe::from_toml(text, None).unwrap_err();
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    }
}

#[test]
fn inputs_stay_inside_the_recipe_dir_and_off_propels_own_paths() {
    let base = "[server]\ntype = \"paper@26.3\"\neula = true\n";
    let cases = [
        (
            format!("plugins = [\"../x.jar\"]\n{base}"),
            "plugins[0].path: \"../x.jar\" must be a relative path inside the recipe directory",
        ),
        (
            format!("plugins = [\"/opt/x.jar\"]\n{base}"),
            "plugins[0].path: \"/opt/x.jar\"",
        ),
        (
            format!("{base}[[files]]\nsrc = \"/etc/shadow\"\ndest = \"x\"\n"),
            "files[0].src: \"/etc/shadow\"",
        ),
        (
            format!("{base}[[files]]\nsrc = \"a/../../b\"\ndest = \"x\"\n"),
            "files[0].src",
        ),
        (format!("{base}[world]\npath = \"..\"\n"), "world.path: \"..\""),
        (
            format!("{base}[[files]]\nsrc = \"a\"\ndest = \"eula.txt\"\n"),
            "files[0].dest: \"eula.txt\" is written by Propel",
        ),
        (
            format!("{base}[[files]]\nsrc = \"a\"\ndest = \".propel/launch.json\"\n"),
            "is written by Propel",
        ),
        (
            format!("{base}[[files]]\nsrc = \"a\"\ndest = \"./paper.jar\"\n"),
            "\"paper.jar\" is written by Propel",
        ),
        (
            format!("{base}[server.properties]\n\"level-name\" = \"plugins\"\n"),
            "level-name: \"plugins\" is one of the server's own",
        ),
        (
            format!("{base}[server.properties]\n\"level-name\" = \"bukkit.yml\"\n"),
            "level-name: \"bukkit.yml\" is one of the server's own",
        ),
        (
            format!("{base}[server.properties]\n\"level-name\" = \"a/b\"\n"),
            "must be one directory name",
        ),
        (format!("name = \"snp_x\"\n{base}"), "must not start with `snp_`"),
        (base.replace("26.3", "26.3?x"), "is not a Paper version"),
        (base.replace("paper@26.3", "paper@26.3#+273"), "must be a number"),
        (
            format!("plugins = [\"hangar:luckperms@5\"]\n{base}"),
            "unknown source \"hangar\"",
        ),
        (
            format!("{base}[snapshot]\nmax_age = \"59s\"\n"),
            "snapshot.max_age: must be ≥ 1m",
        ),
    ];
    for (text, needle) in cases {
        let e = Recipe::from_toml(&text, None)
            .and_then(|r| r.validate_for_build(None))
            .unwrap_err();
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    }
    // `C:`-style single letters are paths, not schemes; `.` and plain subpaths are fine.
    assert!(matches!(
        parse_plugin_shorthand("C:x.jar"),
        Ok(Plugin::Path { .. })
    ));
    for ok in [".", "plugins", "./a/b.jar"] {
        assert!(is_confined(ok), "{ok}");
    }
    assert!(!is_confined("") && !is_confined("a/../.."));
    assert!(
        written_by_propel(".propel") && written_by_propel("eula.txt") && !written_by_propel("eula.txt.bak")
    );
    assert!(is_plugin_jar_name("A.JAR") && !is_plugin_jar_name(".x.jar") && !is_plugin_jar_name("x.zip"));
    validate_snapshot_name("snp").unwrap();
    assert!(max_age_problem("x", HumanDuration::from_secs(60)).is_none());
    assert!(
        max_age_problem("x", HumanDuration::from_secs(1 << 53))
            .unwrap()
            .contains("too long")
    );
}

#[test]
fn confine_follows_symlinks() {
    let d = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("w")).unwrap();
    std::os::unix::fs::symlink(outside.path(), d.path().join("out")).unwrap();
    let ok = confine(d.path(), "w", "world.path", None).unwrap();
    assert_eq!(ok, d.path().canonicalize().unwrap().join("w"));
    let e = confine(d.path(), "out", "world.path", Some("p/propel.toml")).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
    assert!(
        e.to_string()
            .contains("through a symlink, outside the recipe directory"),
        "{e}"
    );
    let e = confine(&d.path().join("nope"), "w", "world.path", None).unwrap_err();
    assert!(e.to_string().contains("the recipe directory"), "{e}");
}

/// The restore ITs' recipe (`tests/it/propel.toml`) stays valid.
#[test]
fn the_restore_it_recipe_is_valid() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/it/propel.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let r = Recipe::from_toml(&text, Some("tests/it/propel.toml")).unwrap();
    r.validate_for_build(Some("tests/it/propel.toml")).unwrap();
    assert_eq!(r.name.as_deref(), Some("it"));
    assert_eq!(r.network.egress, Egress::Nat);
    assert_eq!(r.network.ports, vec![8123]);
    assert_eq!(r.snapshot.warmup.len(), 2);
    assert_eq!(
        r.server.properties["level-seed"],
        PropertyValue::String("propel-it".into())
    );
}
