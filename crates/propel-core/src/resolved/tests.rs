use super::*;
use crate::recipe::tests::spec_example;

const PAPER: &str = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364";

fn sha(n: u8) -> Sha256Hex {
    Sha256Hex([n; 32])
}

fn resolution() -> Resolution {
    Resolution {
        plugins: vec![
            ResolvedFile {
                dest: "plugins/LuckPerms-Bukkit-5.5.71.jar".into(),
                sha256: sha(1),
            },
            ResolvedFile {
                dest: "plugins/Foo-1.2.jar".into(),
                sha256: sha(2),
            },
            ResolvedFile {
                dest: "plugins/my-plugin.jar".into(),
                sha256: sha(3),
            },
        ],
        files: vec![ResolvedFile {
            dest: "plugins/LuckPerms/config.yml".into(),
            sha256: sha(4),
        }],
        world: Some(sha(5)),
        ..Resolution::paper(273, PAPER.parse().unwrap())
    }
}

/// Resolves `text` with [`resolution`]'s digests, the file digest keyed by the recipe's own dest.
fn resolved(text: &str) -> ResolvedRecipe {
    let recipe = Recipe::from_toml(text, None).unwrap();
    let mut res = resolution();
    for (f, r) in recipe.files.iter().zip(&mut res.files) {
        r.dest = normalize_dest(&f.dest).unwrap();
    }
    ResolvedRecipe::new(&recipe, &res).unwrap()
}

/// The spec example's hash, pinned. If this changes, every existing snapshot's `recipe_hash`
/// changes with it: that is a schema change and must be deliberate.
const GOLDEN_RECIPE_HASH: &str = "sha256:738a7a0e3754f45d275f226247c18237d4b7c449cb63899bf87610abcc779bc9";

#[test]
fn recipe_hash_is_pinned_for_the_spec_example() {
    assert_eq!(
        resolved(&spec_example()).recipe_hash().to_string(),
        GOLDEN_RECIPE_HASH
    );
}

#[test]
fn recipe_hash_ignores_toml_formatting_key_order_and_comments() {
    let a = resolved(&spec_example());
    // Same recipe: keys reordered within tables, tables reordered, comments/whitespace removed,
    // inline-table vs array-of-tables spelling for warmup.
    let b = resolved(&format!(
        r#"schema=1
[snapshot]
debug_exec=true
max_age="7d"
prep=true
warmup_join=true
settle="3s"
ready="slp"
[[snapshot.warmup]]
timeout="10s"
expect="successfully created"
line="lp creategroup base"

[network]
dns=["1.1.1.1"]
egress="none"
ports=[8123]

[java]
args=[]
heap="1G"

[vm]
tmp_mib=256
run_mib=768
vcpus=2
memory_mib=2048

[world]
path="fixtures/world"

[[files]]
dest="plugins/LuckPerms/config.yml"
src="test/LuckPerms/config.yml"

[[plugins]]
path="build/libs/my-plugin.jar"
source="path"
[[plugins]]
sha256="{PAPER}"
url="https://example.org/Foo-1.2.jar"
source="url"
[[plugins]]
version="5.5.71"
project="luckperms"
source="modrinth"

[server]
eula=true
sha256="{PAPER}"
type="paper@26.3#273"
properties={{ "view-distance"=6, "online-mode"=false }}
"#
    ));
    assert_eq!(a.recipe_hash(), b.recipe_hash());
}

#[test]
fn recipe_hash_ignores_name_and_input_declaration_order() {
    let a = resolved(&spec_example());
    let renamed = resolved(&spec_example().replace("name   = \"lp-demo\"", "name = \"other\""));
    assert_eq!(a.recipe_hash(), renamed.recipe_hash());
    let mut res = resolution();
    res.plugins.reverse();
    let shuffled = ResolvedRecipe::new(&Recipe::from_toml(&spec_example(), None).unwrap(), &res).unwrap();
    assert_eq!(a.recipe_hash(), shuffled.recipe_hash());
}

#[test]
fn recipe_hash_changes_with_every_server_relevant_input() {
    let base = resolved(&spec_example()).recipe_hash();
    let variants = [
        spec_example().replace("\"view-distance\" = 6", "\"view-distance\" = 7"),
        spec_example().replace("memory_mib = 2048", "memory_mib = 4096"),
        spec_example().replace("vcpus      = 2", "vcpus = 4"),
        spec_example().replace("run_mib    = 768", "run_mib = 512"),
        spec_example().replace("heap = \"1G\"", "heap = \"768M\""),
        spec_example().replace("args = []", "args = [\"-Dfoo=1\"]"),
        spec_example().replace("ports  = [8123]", "ports = [8124]"),
        spec_example().replace("egress = \"none\"", "egress = \"nat\""),
        spec_example().replace("settle   = \"3s\"", "settle = \"21s\""),
        spec_example().replace("warmup_join = true", "warmup_join = false"),
        spec_example().replace("prep     = true", "prep = false"),
        spec_example().replace("max_age  = \"7d\"", "max_age = \"1d\""),
        spec_example().replace("debug_exec = true", "debug_exec = false"),
        spec_example().replace("ready    = \"slp\"", "ready = \"log:Done\""),
        spec_example().replace("lp creategroup base", "lp creategroup other"),
        spec_example().replace(
            "dest = \"plugins/LuckPerms/config.yml\"",
            "dest = \"plugins/LuckPerms/other.yml\"",
        ),
    ];
    for (i, text) in variants.iter().enumerate() {
        assert_ne!(
            resolved(text).recipe_hash(),
            base,
            "variant {i} should change the hash"
        );
    }
    let mut res = resolution();
    res.plugins[0].sha256 = sha(9);
    let changed = ResolvedRecipe::new(&Recipe::from_toml(&spec_example(), None).unwrap(), &res).unwrap();
    assert_ne!(changed.recipe_hash(), base);
}

#[test]
fn dns_is_ignored_offline_and_defaulted_for_nat() {
    let offline = resolved(&spec_example());
    assert!(offline.network.dns.is_empty());
    let no_dns = resolved(&spec_example().replace("dns    = [\"1.1.1.1\"]", ""));
    assert_eq!(offline.recipe_hash(), no_dns.recipe_hash());
    let nat = resolved(
        &spec_example()
            .replace("egress = \"none\"", "egress = \"nat\"")
            .replace("dns    = [\"1.1.1.1\"]", ""),
    );
    assert_eq!(nat.network.dns, vec!["1.1.1.1"]);
    let nat9 = resolved(
        &spec_example()
            .replace("egress = \"none\"", "egress = \"nat\"")
            .replace("1.1.1.1", "9.9.9.9"),
    );
    assert_eq!(nat9.network.dns, vec!["9.9.9.9"]);
}

#[test]
fn derives_the_exact_jvm_args_and_defaults() {
    let r = resolved(&spec_example());
    assert_eq!(
        r.java.args,
        [
            "-Xms1G",
            "-Xmx1G",
            "-XX:+UseG1GC",
            "-javaagent:/opt/propel/propel-guard-agent.jar",
            "-Dsun.net.inetaddr.ttl=0",
            "-Djava.security.properties=/opt/propel/java.security.override"
        ]
    );
    assert!(
        !r.java.args.iter().any(|a| a.contains("negative.ttl")),
        "silently ignored flag [B]"
    );
    assert_eq!(r.properties["white-list"], PropertyValue::Bool(false));
    assert_eq!(r.properties["enable-rcon"], PropertyValue::Bool(false));
    assert_eq!(r.properties["view-distance"], PropertyValue::Int(6));
    assert_eq!(r.snapshot.settle_ms, 3_000);
    assert!(r.snapshot.warmup_join);
    assert_eq!(r.snapshot.max_age_s, 604_800);
    assert_eq!(r.snapshot.warmup[0].timeout_ms, 10_000);
    assert_eq!(r.server.build, Some(273));
    let roles: Vec<_> = r.artifacts.iter().map(|a| (a.role, a.dest.as_str())).collect();
    assert_eq!(
        roles,
        [
            (ArtifactRole::ServerJar, "paper.jar"),
            (ArtifactRole::Plugin, "plugins/Foo-1.2.jar"),
            (ArtifactRole::Plugin, "plugins/LuckPerms-Bukkit-5.5.71.jar"),
            (ArtifactRole::File, "plugins/LuckPerms/config.yml"),
            (ArtifactRole::Plugin, "plugins/my-plugin.jar"),
            (ArtifactRole::World, "world"),
        ]
    );
    let extra = jvm_args(1536, &["-Da=b".into()]);
    assert_eq!(&extra[..2], ["-Xms1536M", "-Xmx1536M"]);
    assert_eq!(extra.last().unwrap(), "-Da=b");
}

#[test]
fn world_dest_follows_level_name_and_log_ready_is_kept() {
    let text = spec_example()
        .replace(
            "\"view-distance\" = 6",
            "\"view-distance\" = 6\n\"level-name\" = \"arena\"",
        )
        .replace("ready    = \"slp\"", "ready = \"log:Done \\\\(\"");
    let r = resolved(&text);
    assert!(
        r.artifacts
            .iter()
            .any(|a| a.role == ArtifactRole::World && a.dest == "arena")
    );
    assert_eq!(r.snapshot.ready.to_string(), "log:Done \\(");
}

#[test]
fn canonical_json_round_trips_and_hashes_to_the_recipe_hash() {
    let r = resolved(&spec_example());
    let bytes = r.canonical_json();
    assert_eq!(crate::digest::Digest::of(&bytes), r.recipe_hash());
    let back: ResolvedRecipe = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(back, r);
    assert!(
        !String::from_utf8(bytes).unwrap().contains("lp-demo"),
        "name is not part of the hash"
    );
}

/// A `[[files]]` dest is hashed in its normalized spelling, and its digest is found by dest,
/// never by position.
#[test]
fn file_dests_are_normalized_and_matched_by_name() {
    let base = resolved(&spec_example()).recipe_hash();
    let respelled = spec_example().replace(
        "dest = \"plugins/LuckPerms/config.yml\"",
        "dest = \"./plugins//LuckPerms/config.yml\"",
    );
    assert_eq!(resolved(&respelled).recipe_hash(), base);
    let recipe = Recipe::from_toml(&spec_example(), None).unwrap();
    let mut res = resolution();
    res.files[0].dest = "plugins/LuckPerms/other.yml".into();
    let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
    assert!(
        e.to_string()
            .contains("no digest for [[files]] dest \"plugins/LuckPerms/config.yml\""),
        "{e}"
    );
    res.files.push(res.files[0].clone());
    let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
    assert!(e.to_string().contains("2 file digests for 1"), "{e}");
}

#[test]
fn resolution_must_agree_with_the_recipe() {
    let recipe = Recipe::from_toml(&spec_example(), None).unwrap();
    let cases: Vec<(Resolution, &str)> = vec![
        (
            {
                let mut r = resolution();
                r.server.build = Some(274);
                r
            },
            "recipe pins build 273, resolution found Some(274)",
        ),
        (
            {
                let mut r = resolution();
                r.server.sha256 = sha(7);
                r
            },
            "server.sha256: recipe pins",
        ),
        (
            Resolution {
                files: vec![],
                ..resolution()
            },
            "file digests",
        ),
        (
            Resolution {
                world: None,
                ..resolution()
            },
            "world digest",
        ),
        (
            Resolution {
                plugins: vec![ResolvedFile {
                    dest: "mods/x.jar".into(),
                    sha256: sha(1),
                }],
                ..resolution()
            },
            "must be plugins/<file>",
        ),
        (
            Resolution {
                plugins: vec![ResolvedFile {
                    dest: "plugins/a/b.jar".into(),
                    sha256: sha(1),
                }],
                ..resolution()
            },
            "must be plugins/<file>",
        ),
        (
            Resolution {
                plugins: vec![
                    ResolvedFile {
                        dest: "plugins/x.jar".into(),
                        sha256: sha(1),
                    },
                    ResolvedFile {
                        dest: "plugins/x.jar".into(),
                        sha256: sha(2),
                    },
                ],
                ..resolution()
            },
            "two inputs write \"plugins/x.jar\"",
        ),
    ];
    for (res, needle) in cases {
        let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    }
    let invalid = Recipe::from_toml(&spec_example().replace("schema = 1", "schema = 3"), None).unwrap();
    assert!(ResolvedRecipe::new(&invalid, &resolution()).is_err());
    // A latest-stable recipe accepts whatever build resolution found.
    let latest = Recipe::from_toml(
        &spec_example()
            .replace("paper@26.3#273", "paper@26.3")
            .replace(&format!("sha256  = \"{PAPER}\""), ""),
        None,
    )
    .unwrap();
    let r = ResolvedRecipe::new(&latest, &{
        let mut r = resolution();
        r.server.build = Some(280);
        r.server.sha256 = sha(8);
        r
    })
    .unwrap();
    assert_eq!((r.server.build, r.server.sha256), (Some(280), sha(8)));
}

/// Readable companion to `GOLDEN_RECIPE_HASH`: the resolved spec example, pretty-printed. A diff
/// here shows exactly which field moved when the hash changes.
#[test]
fn resolved_spec_example_matches_the_committed_golden_file() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/resolved-recipe-v1.json");
    let mut bytes = serde_json::to_vec_pretty(&resolved(&spec_example())).unwrap();
    bytes.push(b'\n');
    if std::env::var_os("PROPEL_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    let golden =
        std::fs::read_to_string(&path).expect("golden file (regenerate with PROPEL_UPDATE_GOLDEN=1)");
    assert_eq!(String::from_utf8(bytes).unwrap(), golden);
    let back: ResolvedRecipe = serde_json::from_str(&golden).unwrap();
    assert_eq!(back.recipe_hash().to_string(), GOLDEN_RECIPE_HASH);
}

#[test]
fn the_launch_config_carries_args_network_tmpfs_and_debug_exec() {
    let r = resolved(&spec_example());
    let l = r.launch_config();
    l.validate().unwrap();
    assert_eq!(l.java.args, r.java.args);
    assert_eq!(l.network.egress, LaunchEgress::None);
    assert!(l.network.dns.is_empty(), "offline: no nameservers");
    assert_eq!((l.vm.run_mib, l.vm.tmp_mib), (768, 256));
    assert!(l.debug_exec);
    let nat = resolved(
        &spec_example()
            .replace("egress = \"none\"", "egress = \"nat\"")
            .replace("debug_exec = true", "debug_exec = false"),
    )
    .launch_config();
    assert_eq!(nat.network.egress, LaunchEgress::Nat);
    assert_eq!(
        nat.network.dns,
        ["1.1.1.1".parse::<std::net::Ipv4Addr>().unwrap()]
    );
    assert!(!nat.debug_exec);
}

#[test]
fn the_bake_key_covers_the_image_content_and_the_assets_only() {
    let assets: Digest = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
    let other_assets: Digest = format!("sha256:{}", "cd".repeat(32)).parse().unwrap();
    let base = resolved(&spec_example());
    let key = base.bake_key(&assets);
    assert_ne!(key, base.bake_key(&other_assets), "assets_hash is in the key");
    assert_ne!(key, base.recipe_hash(), "the key is not the recipe hash");
    // Snapshot-only changes reuse the baked image…
    for (from, to) in [
        ("settle   = \"3s\"", "settle   = \"5s\""),
        ("warmup_join = true", "warmup_join = false"),
        ("ports  = [8123]", "ports  = [8123, 8124]"),
        ("vcpus      = 2", "vcpus      = 4"),
        ("max_age  = \"7d\"", "max_age  = \"1d\""),
        ("prep     = true", "prep     = false"),
        ("memory_mib = 2048", "memory_mib = 4096"),
    ] {
        let r = resolved(&spec_example().replace(from, to));
        assert_eq!(r.bake_key(&assets), key, "{from} → {to} must not re-bake");
        assert_ne!(r.recipe_hash(), base.recipe_hash(), "{from} → {to} re-snapshots");
    }
    // …anything inside the image re-bakes.
    for (from, to) in [
        ("heap = \"1G\"", "heap = \"768M\""),
        ("args = []", "args = [\"-Dx=1\"]"),
        ("egress = \"none\"", "egress = \"nat\""),
        ("\"view-distance\" = 6", "\"view-distance\" = 8"),
        ("run_mib    = 768", "run_mib    = 512"),
        ("debug_exec = true", "debug_exec = false"),
        ("sha256  = ", "\nsha256  = "),
    ] {
        let r = resolved(&spec_example().replace(from, to));
        if from == "sha256  = " {
            assert_eq!(r.bake_key(&assets), key, "formatting never re-bakes");
        } else {
            assert_ne!(r.bake_key(&assets), key, "{from} → {to} must re-bake");
        }
    }
    let mut res = resolution();
    res.plugins[0].sha256 = sha(9);
    let recipe = Recipe::from_toml(&spec_example(), None).unwrap();
    res.files[0].dest = "plugins/LuckPerms/config.yml".into();
    assert_ne!(
        ResolvedRecipe::new(&recipe, &res).unwrap().bake_key(&assets),
        key,
        "a different plugin jar re-bakes"
    );
}

#[test]
fn no_input_writes_into_another_or_onto_propels_files() {
    let art = |role, dest: &str| Artifact {
        role,
        dest: dest.into(),
        sha256: sha(1),
    };
    use ArtifactRole::*;
    let ok = [
        art(ServerJar, "paper.jar"),
        art(Plugin, "plugins/a.jar"),
        art(File, "plugins/A/config.yml"),
        art(World, "world"),
        art(File, "world-notes.txt"),
    ];
    assert_eq!(dest_conflict(&ok), None);
    for (set, needle) in [
        (
            vec![art(Plugin, "plugins/a.jar"), art(File, "plugins")],
            "\"plugins/a.jar\" (Plugin) is inside \"plugins\" (File)",
        ),
        (
            vec![art(World, "world"), art(File, "world/datapacks/x.zip")],
            "inside \"world\" (World)",
        ),
        (vec![art(File, "server.properties")], "is written by Propel"),
        (vec![art(File, ".propel/x")], "is written by Propel"),
    ] {
        let got = dest_conflict(&set).unwrap();
        assert!(got.contains(needle), "{needle}: {got}");
    }
    // Through ResolvedRecipe::new: a [[files]] entry inside the world is refused.
    let text = spec_example().replace(
        "dest = \"plugins/LuckPerms/config.yml\"",
        "dest = \"world/x.yml\"",
    );
    let recipe = Recipe::from_toml(&text, None).unwrap();
    let mut res = resolution();
    res.files[0].dest = "world/x.yml".into();
    let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
    assert!(
        e.to_string().contains("one input cannot write into another"),
        "{e}"
    );
}

#[test]
fn bukkit_yml_defaults_off_the_connection_throttle_unless_the_recipe_brings_one() {
    use crate::resolved::{BUKKIT_YML, DEFAULT_BUKKIT_YML};
    let assets: Digest = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
    let base = resolved(&spec_example());
    assert_eq!(
        base.default_files().into_iter().collect::<Vec<_>>(),
        [(BUKKIT_YML, DEFAULT_BUKKIT_YML.to_owned())]
    );
    assert!(DEFAULT_BUKKIT_YML.ends_with("settings:\n  connection-throttle: -1\n"));
    assert_eq!(base.server_content()["defaults"][BUKKIT_YML], DEFAULT_BUKKIT_YML);
    // A recipe's own bukkit.yml wins: no default, and a different image.
    let text = spec_example().replace(
        "dest = \"plugins/LuckPerms/config.yml\"",
        "dest = \"./bukkit.yml\"",
    );
    let own = resolved(&text);
    assert!(own.artifacts.iter().any(|a| a.dest == BUKKIT_YML));
    assert!(own.default_files().is_empty());
    assert_eq!(own.server_content()["defaults"], serde_json::json!({}));
    assert_ne!(own.bake_key(&assets), base.bake_key(&assets));
    // The defaults' digests are in the recipe hash (snapshots are found by it); none, none.
    assert_eq!(
        base.defaults,
        BTreeMap::from([(
            BUKKIT_YML.to_owned(),
            Sha256Hex::of(DEFAULT_BUKKIT_YML.as_bytes())
        )])
    );
    assert!(own.defaults.is_empty());
    assert!(
        !String::from_utf8(own.canonical_json())
            .unwrap()
            .contains("\"defaults\"")
    );
    let mut other = base.clone();
    other.defaults.insert(BUKKIT_YML.to_owned(), sha(9));
    assert_ne!(other.recipe_hash(), base.recipe_hash());
    // A recipe.json written before the field existed still parses (no defaults).
    let mut old: serde_json::Value = serde_json::from_slice(&own.canonical_json()).unwrap();
    old.as_object_mut().unwrap().remove("defaults");
    let back: ResolvedRecipe = serde_json::from_value(old).unwrap();
    assert_eq!(back.recipe_hash(), own.recipe_hash());
    // bukkit.yml can be replaced, never turned into a directory.
    let text = spec_example().replace(
        "dest = \"plugins/LuckPerms/config.yml\"",
        "dest = \"bukkit.yml/x.yml\"",
    );
    let recipe = Recipe::from_toml(&text, None).unwrap();
    let mut res = resolution();
    res.files[0].dest = "bukkit.yml/x.yml".into();
    let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
    assert!(
        e.to_string()
            .contains("\"bukkit.yml/x.yml\" (File) is inside \"bukkit.yml\", a file Propel writes"),
        "{e}"
    );
}
