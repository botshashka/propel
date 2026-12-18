//! Resolution of every server type, through the scripted transport and the captured API
//! responses (digests swapped for bytes a test can serve, the shape kept).

use super::*;
use crate::assets::download::tests::Routes;
use crate::resolved::ArtifactRole;
use propel_proto::ErrorCode;

fn recipe(text: &str) -> Recipe {
    Recipe::from_toml(text, Some("proj/propel.toml")).unwrap()
}

fn sha1_hex(b: &[u8]) -> String {
    use sha1::Digest as _;
    hex::encode(sha1::Sha1::digest(b))
}

fn md5_hex(b: &[u8]) -> String {
    use md5::Digest as _;
    hex::encode(md5::Md5::digest(b))
}

/// A captured Fill response with one download's sha256 and size swapped for `bytes`'.
fn fill_for(path: &str, real_sha: &str, real_size: u64, bytes: &[u8]) -> String {
    let body = golden(path);
    assert!(body.contains(real_sha) && body.contains(&format!("\"size\":{real_size}")));
    body.replacen(real_sha, &Sha256Hex::of(bytes).to_string(), 1)
        .replacen(
            &format!("\"size\":{real_size}"),
            &format!("\"size\":{}", bytes.len()),
            1,
        )
}

/// `routes`, with `over` replacing (or adding) the replies of its URLs.
fn routes_with(routes: Routes, over: Routes) -> Arc<Fake> {
    let mut all: Vec<(String, Vec<Reply>)> = routes
        .into_iter()
        .filter(|(u, _)| !over.iter().any(|(o, _)| o == u))
        .collect();
    all.extend(over);
    Fake::with(all)
}

fn assert_err(e: &PropelError, code: ErrorCode, needle: &str) {
    assert_eq!(e.code(), code, "{e}");
    assert!(e.to_string().contains(needle), "{needle}: {e}");
}

fn has_artifact(r: &ResolvedRecipe, role: ArtifactRole, dest: &str, sha256: Sha256Hex) -> bool {
    r.artifacts
        .iter()
        .any(|a| a.role == role && a.dest == dest && a.sha256 == sha256)
}

/// A remote env: its own store, the recipe directory out of reach.
fn remote() -> Env {
    let r = env();
    Env {
        dir: r.dir.with_file_name("absent"),
        ..r
    }
}

fn upload(e: &Env, bytes: &[u8]) -> String {
    e.store
        .ingest(bytes, &crate::store::Check::default())
        .unwrap()
        .0
        .to_string()
}

// ---- Folia -------------------------------------------------------------------------------------

const FOLIA_SHA: &str = "a49e498c4973edbd1aaac2ca72da72e06ad8d423842f6a9595fab60e33f07cab";
const FOLIA_URL: &str = "https://fill-data.papermc.io/v1/objects/a49e498c4973edbd1aaac2ca72da72e06ad8d423842f6a9595fab60e33f07cab/folia-26.3-30.jar";
const PLUGIN_URL: &str = "https://e.org/dl/F-1.0.jar";

fn folia_routes(folia: &[u8], plugin: &[u8]) -> Routes {
    vec![
        (
            format!("{FILL}/projects/folia/versions/26.3/builds?channel=STABLE"),
            vec![ok(fill_for(
                "fill/folia-26.3-builds-stable.json",
                FOLIA_SHA,
                55_612_004,
                folia,
            )
            .as_bytes())],
        ),
        (FOLIA_URL.into(), vec![ok(folia)]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
        (PLUGIN_URL.into(), vec![ok(plugin)]),
    ]
}

fn folia_recipe(plugin: &[u8]) -> Recipe {
    recipe(&format!(
        "[server]\ntype = \"folia@26.3\"\neula = true\n[[plugins]]\nsource = \"url\"\n\
         url = \"{PLUGIN_URL}\"\nsha256 = \"{}\"\n",
        Sha256Hex::of(plugin)
    ))
}

#[test]
fn folia_seeds_its_paperclip_and_runs_only_folia_supported_plugins() {
    let e = env();
    let folia = paperclip(b"folia");
    let good = crate::jar::tests::zip(&[("plugin.yml", b"name: F\nfolia-supported: true\n", true)]);
    let out = resolve(
        &e,
        Fake::with(folia_routes(&folia, &good)),
        &folia_recipe(&good),
        None,
        false,
    )
    .unwrap();
    let s = &out.lock.server;
    assert_eq!(
        (&s.kind, s.version.as_str(), s.build, s.url.as_str()),
        (&ServerType::Folia, "26.3", Some(30), FOLIA_URL)
    );
    assert_eq!(s.sha256, Sha256Hex::of(&folia));
    assert_eq!(
        s.vanilla,
        Some(LockedVanilla {
            url: VANILLA_URL.into(),
            sha1: None,
            sha256: Sha256Hex::of(VANILLA),
        })
    );
    assert_eq!(out.downloads, 3, "folia, its vanilla jar, the plugin");
    assert!(has_artifact(
        &out.resolved,
        ArtifactRole::Seed,
        "cache/mojang_26.3.jar",
        Sha256Hex::of(VANILLA)
    ));
    assert!(
        !out.resolved.bake_offline(),
        "seeded, but a plugin keeps the bake online"
    );

    // A plugin that doesn't declare folia-supported is refused, naming it.
    let bad = crate::jar::tests::zip(&[("plugin.yml", b"name: N\n", true)]);
    let err = resolve(
        &e,
        Fake::with(folia_routes(&folia, &bad)),
        &folia_recipe(&bad),
        None,
        false,
    )
    .unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "plugins: plugins/F-1.0.jar can't run on Folia: its plugin.yml does not declare \
         folia-supported: true",
    );
    assert!(err.to_string().contains("proj/propel.toml"), "{err}");

    // Modrinth is asked for Folia's own loader.
    let lp =
        recipe("[server]\ntype = \"folia@26.3\"\neula = true\nplugins = [\"modrinth:luckperms@5.5.71\"]\n");
    let url = modrinth::versions_url_for(MODRINTH, "luckperms", &modrinth::FOLIA_LOADERS, &[]);
    assert!(url.contains("loaders=%5B%22folia%22%5D"), "{url}");
    let t = routes_with(folia_routes(&folia, &good), vec![(url, vec![status(404)])]);
    let err = resolve(&e, t, &lp, None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "plugins[0]: Modrinth has no project \"luckperms\"",
    );
}

// ---- Velocity ----------------------------------------------------------------------------------

const VELOCITY_SHA: &str = "b4e3164df5377346854dc6cb9e6a78022b1946ff69e89676313f5f6f1c6f0fb3";
const VELOCITY_URL: &str = "https://fill-data.papermc.io/v1/objects/b4e3164df5377346854dc6cb9e6a78022b1946ff69e89676313f5f6f1c6f0fb3/velocity-3.5.1-615.jar";
const VELOCITY_JAR: &[u8] = b"fake velocity jar";
const SECRET: &[u8] = b"s3cr3t\n";

fn velocity_routes() -> Routes {
    vec![
        (
            format!("{FILL}/projects/velocity/versions/3.5.1/builds"),
            vec![ok(fill_for(
                "fill/velocity-3.5.1-builds.json",
                VELOCITY_SHA,
                18_932_366,
                VELOCITY_JAR,
            )
            .as_bytes())],
        ),
        (VELOCITY_URL.into(), vec![ok(VELOCITY_JAR)]),
    ]
}

const VELOCITY_RECIPE: &str =
    "[server]\ntype = \"velocity@3.5.1\"\n[server.velocity]\nforwarding_secret_file = \"secret.txt\"\n";

#[test]
fn velocity_takes_its_latest_recommended_build_and_its_forwarding_secret() {
    let e = env();
    std::fs::write(e.dir.join("secret.txt"), SECRET).unwrap();
    let r = recipe(VELOCITY_RECIPE);
    let out = resolve(&e, Fake::with(velocity_routes()), &r, None, false).unwrap();
    let s = &out.lock.server;
    assert_eq!(
        (&s.kind, s.build, s.url.as_str(), s.vanilla.as_ref()),
        (&ServerType::Velocity, Some(615), VELOCITY_URL, None),
        "RECOMMENDED is a release for Velocity; a proxy has no vanilla jar"
    );
    assert_eq!(
        out.lock.secret,
        Some(LockedSecret {
            path: "secret.txt".into(),
            sha256: Sha256Hex::of(SECRET),
        })
    );
    assert!(has_artifact(
        &out.resolved,
        ArtifactRole::Secret,
        crate::resolved::FORWARDING_SECRET,
        Sha256Hex::of(SECRET)
    ));
    assert!(out.resolved.bake_offline());
    assert_eq!(out.downloads, 1);
    // The lock reproduces it offline.
    let again = resolve(&e, Fake::with(vec![]), &r, Some(&out.lock), true).unwrap();
    assert_eq!(again.lock, out.lock);
    // A changed secret is a lock change, named.
    std::fs::write(e.dir.join("secret.txt"), b"other").unwrap();
    let err = resolve(&e, Fake::with(vec![]), &r, Some(&out.lock), true).unwrap_err();
    assert!(
        err.to_string()
            .contains("server.velocity.forwarding_secret_file: the secret changed"),
        "{err}"
    );
    std::fs::remove_file(e.dir.join("secret.txt")).unwrap();
    let err = resolve(&e, Fake::with(vec![]), &r, Some(&out.lock), false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "server.velocity.forwarding_secret_file: \"secret.txt\":",
    );
    std::fs::create_dir(e.dir.join("secret.txt")).unwrap();
    let err = resolve(&e, Fake::with(vec![]), &r, Some(&out.lock), false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "server.velocity.forwarding_secret_file: ",
    );
    assert!(err.to_string().contains("is not a file"), "{err}");

    // Uploaded: the same lock, from the blob.
    let rem = remote();
    let inputs = UploadedInputs {
        forwarding_secret: Some(upload(&rem, SECRET)),
        ..UploadedInputs::default()
    };
    let got = resolve_uploaded(
        &rem,
        Fake::with(velocity_routes()),
        &r,
        None,
        false,
        Some(&inputs),
    )
    .unwrap();
    assert_eq!(got.lock, out.lock);
    let err = resolve_uploaded(
        &rem,
        Fake::with(velocity_routes()),
        &r,
        None,
        false,
        Some(&UploadedInputs::default()),
    )
    .unwrap_err();
    assert_err(
        &err,
        ErrorCode::InvalidArgument,
        "inputs.forwarding_secret: missing",
    );
}

#[test]
fn velocity_refuses_a_pinned_beta_and_a_version_with_no_release() {
    let e = env();
    let pinned = recipe("[server]\ntype = \"velocity@4.3.2-SNAPSHOT#58\"\n");
    let t = Fake::with(vec![(
        format!("{FILL}/projects/velocity/versions/4.3.2-SNAPSHOT/builds/58"),
        vec![ok(
            golden("fill/velocity-4.3.2-SNAPSHOT-builds-latest.json").as_bytes()
        )],
    )]);
    let err = resolve(&e, t, &pinned, None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "server.type: Velocity 4.3.2-SNAPSHOT build 58 is a BETA build; Propel runs STABLE or \
         RECOMMENDED builds",
    );
    let latest = recipe("[server]\ntype = \"velocity@4.3.2-SNAPSHOT\"\n");
    let t = Fake::with(vec![(
        format!("{FILL}/projects/velocity/versions/4.3.2-SNAPSHOT/builds"),
        vec![ok(golden("fill/velocity-4.3.2-SNAPSHOT-builds.json").as_bytes())],
    )]);
    let err = resolve(&e, t, &latest, None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "server.type: Velocity 4.3.2-SNAPSHOT has no STABLE or RECOMMENDED build yet; pin one \
         with type = \"velocity@4.3.2-SNAPSHOT#<build>\"",
    );
    // A pinned STABLE build is fine.
    let jar = b"fake velocity 4.3.1";
    let t = Fake::with(vec![
        (
            format!("{FILL}/projects/velocity/versions/4.3.1/builds/45"),
            vec![ok(fill_for(
                "fill/velocity-4.3.1-build-45.json",
                "0844bcabdcdb4f5b875906fd4c3365bc1bb76918e42bc595ed88ad195258dd75",
                42_342_611,
                jar,
            )
            .as_bytes())],
        ),
        (
            "https://fill-data.papermc.io/v1/objects/0844bcabdcdb4f5b875906fd4c3365bc1bb76918e42bc595ed88ad195258dd75/velocity-4.3.1-45.jar".into(),
            vec![ok(jar)],
        ),
    ]);
    let out = resolve(
        &e,
        t,
        &recipe("[server]\ntype = \"velocity@4.3.1#45\"\n"),
        None,
        false,
    )
    .unwrap();
    assert_eq!(out.lock.server.build, Some(45));
    assert!(out.lock.secret.is_none());
    // Its jar in the store, it resolves again with the network down, to the same lock.
    let t = Fake::unreachable();
    let again = resolve(
        &e,
        t.clone(),
        &recipe("[server]\ntype = \"velocity@4.3.1#45\"\n"),
        None,
        false,
    )
    .unwrap();
    assert!(t.urls().is_empty(), "{:?}", t.urls());
    assert_eq!((again.lock, again.downloads), (out.lock, 0));
    // Velocity plugins are Velocity's on Modrinth.
    let url = modrinth::versions_url_for(MODRINTH, "luckperms", &modrinth::VELOCITY_LOADERS, &[]);
    assert!(url.contains("loaders=%5B%22velocity%22%5D"), "{url}");
    let t = routes_with(velocity_routes(), vec![(url, vec![status(404)])]);
    let err = resolve(
        &e,
        t,
        &recipe("[server]\ntype = \"velocity@3.5.1\"\nplugins = [\"modrinth:luckperms@5.5.71\"]\n"),
        None,
        false,
    )
    .unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "plugins[0]: Modrinth has no project \"luckperms\"",
    );
}

const LP_VELOCITY: &[u8] = b"fake luckperms velocity jar";
const LP_VELOCITY_URL: &str =
    "https://cdn.modrinth.com/data/Vebnzrzj/versions/tamnmXad/LuckPerms-Velocity-5.5.71.jar";

/// The captured Velocity list with v5.5.71's sha512 and size swapped for [`LP_VELOCITY`]'s.
fn lp_velocity_versions() -> String {
    let body = golden("modrinth/luckperms-versions-velocity.json");
    let real: serde_json::Value = serde_json::from_str(&body).unwrap();
    let f = &real[1]["files"][0];
    assert_eq!(f["url"], LP_VELOCITY_URL);
    body.replace(f["hashes"]["sha512"].as_str().unwrap(), &sha512_hex(LP_VELOCITY))
        .replace(
            &format!("\"size\":{}", f["size"]),
            &format!("\"size\":{}", LP_VELOCITY.len()),
        )
}

#[test]
fn a_modrinth_pin_locked_for_another_loader_is_resolved_again() {
    let e = env();
    // A Paper recipe locks LuckPerms' Bukkit jar (an entry with no loader, as v0.1 wrote it).
    let paper =
        recipe("plugins = [\"modrinth:luckperms@5.5.71\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n");
    let paper_lock = resolve(&e, online(), &paper, None, false).unwrap().lock;
    assert!(matches!(
        &paper_lock.plugins[0],
        LockedPlugin::Modrinth {
            loader: None,
            game_version: None,
            ..
        }
    ));
    assert!(
        !paper_lock.to_toml().contains("loader ="),
        "{}",
        paper_lock.to_toml()
    );
    // The recipe becomes a Velocity one: the same pin is Velocity's jar now, never the Bukkit one.
    let velocity = recipe("plugins = [\"modrinth:luckperms@5.5.71\"]\n[server]\ntype = \"velocity@3.5.1\"\n");
    let url = modrinth::versions_url_for(MODRINTH, "luckperms", &modrinth::VELOCITY_LOADERS, &[]);
    let t = routes_with(
        velocity_routes(),
        vec![
            (url, vec![ok(lp_velocity_versions().as_bytes())]),
            (LP_VELOCITY_URL.into(), vec![ok(LP_VELOCITY)]),
        ],
    );
    let out = resolve(&e, t, &velocity, Some(&paper_lock), false).unwrap();
    assert_eq!(out.lock.plugins.len(), 1);
    match &out.lock.plugins[0] {
        LockedPlugin::Modrinth {
            dest,
            sha256,
            loader,
            game_version,
            ..
        } => {
            assert_eq!(dest, "plugins/LuckPerms-Velocity-5.5.71.jar");
            assert_eq!(*sha256, Sha256Hex::of(LP_VELOCITY));
            assert_eq!(
                (loader.as_deref(), game_version.as_deref()),
                (Some("velocity"), None)
            );
        }
        other => panic!("{other:?}"),
    }
    let text = out.lock.to_toml();
    assert!(text.contains("loader = \"velocity\""), "{text}");
    assert_eq!(Lock::from_toml(&text, None).unwrap(), out.lock);
    // Offline, the Velocity lock reproduces itself.
    let again = resolve(&e, Fake::with(vec![]), &velocity, Some(&out.lock), true).unwrap();
    assert_eq!(again.lock, out.lock);
    // A pin resolved for the Paper family is not locked for Velocity.
    let mut stale = out.lock.clone();
    if let LockedPlugin::Modrinth { loader, .. } = &mut stale.plugins[0] {
        *loader = None;
    }
    let err = resolve(&e, Fake::with(vec![]), &velocity, Some(&stale), true).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "--locked: propel.lock is out of date: modrinth:luckperms@5.5.71 is not locked",
    );
    // Nor is it the lock's own offline resolution.
    let err = stale.resolution(&velocity, None).unwrap_err();
    assert!(err.to_string().contains("is not in the recipe"), "{err}");
}

// ---- Purpur ------------------------------------------------------------------------------------

const PURPUR_MD5: &str = "ac6615584dee8a92947ae2e5c927c2d1";

fn purpur_jar() -> Vec<u8> {
    paperclip(b"purpur")
}

fn purpur_dl() -> String {
    purpur::download_url(purpur::BASE, "26.3", 2662)
}

/// The captured build document, its md5 swapped for [`purpur_jar`]'s.
fn purpur_doc(path: &str) -> String {
    let body = golden(path);
    assert!(body.contains(PURPUR_MD5));
    body.replace(PURPUR_MD5, &md5_hex(&purpur_jar()))
}

fn purpur_routes() -> Routes {
    vec![
        (
            purpur::build_url(purpur::BASE, "26.3", None),
            vec![ok(purpur_doc("purpur/26.3-latest.json").as_bytes())],
        ),
        (
            purpur::build_url(purpur::BASE, "26.3", Some(2662)),
            vec![ok(purpur_doc("purpur/26.3-2662.json").as_bytes())],
        ),
        (purpur_dl(), vec![ok(&purpur_jar())]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
    ]
}

const PURPUR: &str = "[server]\ntype = \"purpur@26.3\"\neula = true\n";

#[test]
fn purpur_pins_the_sha256_of_its_md5_checked_jar_and_seeds_it() {
    let e = env();
    let out = resolve(&e, Fake::with(purpur_routes()), &recipe(PURPUR), None, false).unwrap();
    let s = &out.lock.server;
    assert_eq!(
        (&s.kind, s.build, s.url.as_str()),
        (&ServerType::Purpur, Some(2662), purpur_dl().as_str())
    );
    assert_eq!(s.md5.as_deref(), Some(md5_hex(&purpur_jar()).as_str()));
    assert_eq!(s.sha256, Sha256Hex::of(&purpur_jar()));
    assert_eq!(s.vanilla.as_ref().unwrap().sha256, Sha256Hex::of(VANILLA));
    assert_eq!(out.downloads, 2, "purpur and its vanilla jar");
    assert!(out.resolved.bake_offline());
    assert!(has_artifact(
        &out.resolved,
        ArtifactRole::Seed,
        "cache/mojang_26.3.jar",
        Sha256Hex::of(VANILLA)
    ));
    // --locked reuses the pinned sha256, with no network.
    let again = resolve(&e, Fake::with(vec![]), &recipe(PURPUR), Some(&out.lock), true).unwrap();
    assert_eq!((again.lock.clone(), again.downloads), (out.lock.clone(), 0));
    // A locked jar that went missing is fetched again and md5-checked against the lock.
    std::fs::remove_file(e.store.blob(&s.sha256)).unwrap();
    let t = Fake::with(vec![(purpur_dl(), vec![ok(&purpur_jar())])]);
    let again = resolve(&e, t, &recipe(PURPUR), Some(&out.lock), true).unwrap();
    assert_eq!(again.downloads, 1);
    // A pinned build is asked for by number; an upper-case md5 is locked lower-case.
    let e = env();
    let upper = purpur_doc("purpur/26.3-2662.json").replace(
        &md5_hex(&purpur_jar()),
        &md5_hex(&purpur_jar()).to_ascii_uppercase(),
    );
    let t = routes_with(
        purpur_routes(),
        vec![(
            purpur::build_url(purpur::BASE, "26.3", Some(2662)),
            vec![ok(upper.as_bytes())],
        )],
    );
    let out = resolve(
        &e,
        t,
        &recipe("[server]\ntype = \"purpur@26.3#2662\"\neula = true\n"),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        out.lock.server.md5.as_deref(),
        Some(md5_hex(&purpur_jar()).as_str())
    );
}

#[test]
fn purpur_refuses_failed_missing_and_mismatched_builds() {
    let e = env();
    let latest = purpur::build_url(purpur::BASE, "26.3", None);
    let failed = purpur_doc("purpur/26.3-latest.json").replace("\"SUCCESS\"", "\"FAILURE\"");
    let t = routes_with(
        purpur_routes(),
        vec![(latest.clone(), vec![ok(failed.as_bytes())])],
    );
    let err = resolve(&e, t, &recipe(PURPUR), None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "server.type: Purpur 26.3 build 2662 is a failed build (result \"FAILURE\"); pin a \
         successful one with type = \"purpur@26.3#<build>\"",
    );

    let t = Fake::with(vec![(
        purpur::build_url(purpur::BASE, "9.9", None),
        vec![Reply::Ok(404, vec![], golden("purpur/9.9-404.json").into_bytes())],
    )]);
    let err = resolve(
        &e,
        t,
        &recipe("[server]\ntype = \"purpur@9.9\"\neula = true\n"),
        None,
        false,
    )
    .unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "server.type: Purpur has no version \"9.9\"",
    );

    let t = Fake::with(vec![(
        purpur::build_url(purpur::BASE, "26.3", Some(99999)),
        vec![Reply::Ok(
            404,
            vec![],
            golden("purpur/26.3-99999-404.json").into_bytes(),
        )],
    )]);
    let err = resolve(
        &e,
        t,
        &recipe("[server]\ntype = \"purpur@26.3#99999\"\neula = true\n"),
        None,
        false,
    )
    .unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "server.type: Purpur 26.3 has no build 99999",
    );

    let t = Fake::with(vec![(latest.clone(), vec![status(403)])]);
    let err = resolve(&e, t, &recipe(PURPUR), None, false).unwrap_err();
    assert_err(&err, ErrorCode::DownloadFailed, "HTTP 403");

    // Purpur answering a pinned request with another build is a broken mirror.
    let t = Fake::with(vec![(
        purpur::build_url(purpur::BASE, "26.3", Some(2661)),
        vec![ok(purpur_doc("purpur/26.3-2662.json").as_bytes())],
    )]);
    let err = resolve(
        &e,
        t,
        &recipe("[server]\ntype = \"purpur@26.3#2661\"\neula = true\n"),
        None,
        false,
    )
    .unwrap_err();
    assert_err(
        &err,
        ErrorCode::DownloadFailed,
        "asked for 26.3 build 2661, Purpur answered 26.3 build 2662",
    );
    let t = routes_with(
        purpur_routes(),
        vec![(
            latest.clone(),
            vec![ok(
                br#"{"version":"26.3","build":"x","result":"SUCCESS","md5":"00"}"#,
            )],
        )],
    );
    let err = resolve(&e, t, &recipe(PURPUR), None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::DownloadFailed,
        "Purpur build \"x\" is not a number",
    );

    // The jar must match Purpur's md5: the real md5 against bytes that aren't its jar.
    let t = routes_with(
        purpur_routes(),
        vec![(
            latest.clone(),
            vec![ok(golden("purpur/26.3-latest.json").as_bytes())],
        )],
    );
    let err = resolve(&e, t, &recipe(PURPUR), None, false).unwrap_err();
    assert_err(&err, ErrorCode::DownloadFailed, "md5 mismatch");
    assert!(!e.store.blob(&Sha256Hex::of(&purpur_jar())).exists());

    // A recipe's sha256 pin is checked against what was downloaded.
    let pinned = recipe(&format!("{PURPUR}sha256 = \"{}\"\n", Sha256Hex([7; 32])));
    let err = resolve(&e, Fake::with(purpur_routes()), &pinned, None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        &format!(
            "server.sha256: the recipe pins {}, but Purpur 26.3 build 2662 is {}",
            Sha256Hex([7; 32]),
            Sha256Hex::of(&purpur_jar())
        ),
    );
}

const PURPUR_2662: &str = "[server]\ntype = \"purpur@26.3#2662\"\neula = true\n";

fn purpur_pinned(sha256: Sha256Hex) -> Recipe {
    recipe(&format!("{PURPUR_2662}sha256 = \"{sha256}\"\n"))
}

#[test]
fn a_pinned_purpur_build_in_the_store_resolves_with_no_network() {
    let e = env();
    let pinned = recipe(PURPUR_2662);
    // Nothing in the store yet: the network is needed.
    let err = resolve(&e, Fake::unreachable(), &pinned, None, false).unwrap_err();
    assert_err(&err, ErrorCode::DownloadFailed, "network is unreachable");
    let first = resolve(&e, Fake::with(purpur_routes()), &pinned, None, false).unwrap();
    assert_eq!(first.downloads, 2, "purpur and its vanilla jar");

    // No lock, the network down: no request at all, and the same lock (so the same recipe hash).
    let t = Fake::unreachable();
    let again = resolve(&e, t.clone(), &pinned, None, false).unwrap();
    assert!(t.urls().is_empty(), "{:?}", t.urls());
    assert_eq!((&again.lock, again.downloads), (&first.lock, 0));
    // The same with the recipe's sha256 pin; one that isn't this build's jar is refused, offline.
    let sha = Sha256Hex::of(&purpur_jar());
    let t = Fake::unreachable();
    let out = resolve(&e, t.clone(), &purpur_pinned(sha), None, false).unwrap();
    assert_eq!((&out.lock.server, t.urls().len()), (&first.lock.server, 0));
    let t = Fake::unreachable();
    let err = resolve(&e, t.clone(), &purpur_pinned(Sha256Hex([7; 32])), None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        &format!(
            "server.sha256: the recipe pins {}, but Purpur 26.3 build 2662 is {sha}",
            Sha256Hex([7; 32])
        ),
    );
    assert!(t.urls().is_empty(), "{:?}", t.urls());

    // The newest build is still asked for; the jar it names is not downloaded again.
    let t = Fake::with(purpur_routes());
    let latest = resolve(&e, t.clone(), &recipe(PURPUR), None, false).unwrap();
    assert_eq!(t.urls(), [purpur::build_url(purpur::BASE, "26.3", None)]);
    assert_eq!((&latest.lock.server, latest.downloads), (&first.lock.server, 0));
    // Unless Purpur's md5 says it's another jar than the one recorded.
    let other = purpur_doc("purpur/26.3-latest.json").replace(&md5_hex(&purpur_jar()), &md5_hex(b"x"));
    let t = routes_with(
        purpur_routes(),
        vec![(
            purpur::build_url(purpur::BASE, "26.3", None),
            vec![ok(other.as_bytes())],
        )],
    );
    let err = resolve(&e, t.clone(), &recipe(PURPUR), None, false).unwrap_err();
    assert_err(&err, ErrorCode::DownloadFailed, "md5 mismatch");
    assert!(t.urls().contains(&purpur_dl()));

    // An entry whose jar is gone counts for nothing: Purpur is asked again.
    std::fs::remove_file(e.store.blob(&sha)).unwrap();
    let t = Fake::with(purpur_routes());
    let out = resolve(&e, t.clone(), &pinned, None, false).unwrap();
    assert_eq!((&out.lock, out.downloads), (&first.lock, 1));
    assert!(t.urls().contains(&purpur_dl()));
    // An entry of another endpoint's is not this resolver's: asked again too.
    let mut moved = first.lock.server.clone();
    moved.url = purpur::download_url("https://mirror.test/v2/purpur", "26.3", 2662);
    known::record(&e.store, &moved);
    let t = Fake::with(purpur_routes());
    resolve(&e, t.clone(), &pinned, None, false).unwrap();
    assert!(
        t.urls()
            .contains(&purpur::build_url(purpur::BASE, "26.3", Some(2662)))
    );
}

#[test]
fn a_purpur_sha256_pin_finds_its_jar_in_the_store_without_an_entry() {
    let e = env();
    let first = resolve(&e, Fake::with(purpur_routes()), &recipe(PURPUR_2662), None, false).unwrap();
    std::fs::remove_dir_all(e.store.servers_index_dir()).unwrap();
    let sha = Sha256Hex::of(&purpur_jar());
    let t = Fake::unreachable();
    let out = resolve(&e, t.clone(), &purpur_pinned(sha), None, false).unwrap();
    assert!(t.urls().is_empty(), "{:?}", t.urls());
    assert_eq!(out.lock.server, first.lock.server, "the md5 is the jar's own");
    // A recipe's word is never recorded for other recipes: only Purpur's is.
    assert!(!e.store.servers_index_dir().exists());
    // Without the pin, Purpur is asked (and the build recorded).
    let t = Fake::with(purpur_routes());
    resolve(&e, t.clone(), &recipe(PURPUR_2662), None, false).unwrap();
    assert!(!t.urls().is_empty());
    assert!(e.store.servers_index_dir().join("purpur+26.3+2662").is_file());

    // A pinned jar that no longer hashes to its name is downloaded again, and replaced.
    std::fs::remove_dir_all(e.store.servers_index_dir()).unwrap();
    let blob = e.store.blob(&sha);
    let mut perm = std::fs::metadata(&blob).unwrap().permissions();
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "a test corrupting a read-only blob"
    )]
    perm.set_readonly(false);
    std::fs::set_permissions(&blob, perm).unwrap();
    std::fs::write(&blob, b"bit rot").unwrap();
    let t = Fake::with(purpur_routes());
    let out = resolve(&e, t.clone(), &purpur_pinned(sha), None, false).unwrap();
    assert!(t.urls().contains(&purpur_dl()));
    assert_eq!(out.lock.server, first.lock.server);
    assert_eq!(std::fs::read(&blob).unwrap(), purpur_jar());
}

// ---- Fabric ------------------------------------------------------------------------------------

const LAUNCHER: &[u8] = b"fake fabric server launcher";
const DOC_URL: &str =
    "https://piston-meta.mojang.com/v1/packages/a49f7d618fe9028d0a983d6dc24c8194b0e5dfb7/26.3.json";
const LOADER_SHA: &str = "d0c5a082e07410aaff9de7ab196aa6b4236002870f9ba3ad5c1260fcce5110ad";

/// Mojang's captured 26.3 document, its server download swapped for [`VANILLA`].
fn mojang_doc() -> String {
    let real = "\"sha1\": \"33680f5f2ac32864d6d7cf5e56a705fdb3e05f4c\", \"size\": 62294556";
    let body = golden("mojang/26.3.json");
    assert!(body.contains(real));
    body.replace(
        real,
        &format!("\"sha1\": \"{}\", \"size\": {}", sha1_hex(VANILLA), VANILLA.len()),
    )
}

/// Mojang's captured manifest, 26.3's document digest swapped for `doc`'s.
fn mojang_manifest(doc: &str) -> String {
    let real = "\"sha1\": \"a49f7d618fe9028d0a983d6dc24c8194b0e5dfb7\"";
    let body = golden("mojang/version_manifest_v2.json");
    assert!(body.contains(real));
    body.replace(real, &format!("\"sha1\": \"{}\"", sha1_hex(doc.as_bytes())))
}

fn launcher_url() -> String {
    fabric::launcher_url(fabric::META, "26.3", "0.20.1", "1.1.2")
}

fn fabric_routes() -> Routes {
    let m = fabric::META;
    let g = |p: &str| vec![ok(golden(p).as_bytes())];
    let doc = mojang_doc();
    vec![
        (fabric::versions_url(m, "game"), g("fabric/versions-game.json")),
        (
            fabric::versions_url(m, "loader"),
            g("fabric/versions-loader.json"),
        ),
        (
            fabric::versions_url(m, "installer"),
            g("fabric/versions-installer.json"),
        ),
        (
            fabric::pair_url(m, "26.3", "0.20.1"),
            g("fabric/versions-loader-26.3-0.20.1.json"),
        ),
        (
            fabric::server_json_url(m, "26.3", "0.20.1"),
            g("fabric/loader-26.3-0.20.1-server-json.json"),
        ),
        (
            fabric::sidecar_url(fabric::MAVEN, "net.fabricmc:fabric-loader:0.20.1").unwrap(),
            g("fabric/loader-0.20.1.jar.sha256"),
        ),
        (launcher_url(), vec![ok(LAUNCHER)]),
        (
            mojang::MANIFEST.into(),
            vec![ok(mojang_manifest(&doc).as_bytes())],
        ),
        (DOC_URL.into(), vec![ok(doc.as_bytes())]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
    ]
}

const FABRIC: &str = "[server]\ntype = \"fabric@26.3\"\neula = true\n";

#[test]
fn fabric_pins_its_launcher_libraries_and_vanilla_jar() {
    let e = env();
    let t = Fake::with(fabric_routes());
    let out = resolve(&e, t.clone(), &recipe(FABRIC), None, false).unwrap();
    let s = &out.lock.server;
    assert_eq!(
        (
            &s.kind,
            s.version.as_str(),
            s.build,
            s.loader.as_deref(),
            s.installer.as_deref()
        ),
        (&ServerType::Fabric, "26.3", None, Some("0.20.1"), Some("1.1.2")),
        "the latest stable loader and installer"
    );
    assert_eq!(
        (s.url.clone(), s.sha256),
        (launcher_url(), Sha256Hex::of(LAUNCHER))
    );
    assert_eq!(
        s.vanilla,
        Some(LockedVanilla {
            url: VANILLA_URL.into(),
            sha1: Some(sha1_hex(VANILLA)),
            sha256: Sha256Hex::of(VANILLA),
        })
    );
    let names: Vec<&str> = s.libraries.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names.len(), 7);
    assert!(names.is_sorted(), "{names:?}");
    let loader = s
        .libraries
        .iter()
        .find(|l| l.name == "net.fabricmc:fabric-loader:0.20.1")
        .unwrap();
    assert_eq!(loader.sha256.to_string(), LOADER_SHA, "from the Maven sidecar");
    let asm = s
        .libraries
        .iter()
        .find(|l| l.name == "org.ow2.asm:asm:9.10.1")
        .unwrap();
    assert_eq!(
        asm.sha256.to_string(),
        "ed825d10ab1399c8c0cb669e688cf0c8c82629b4c8399b58352b68e92ca10fcb",
        "from the server json"
    );
    assert_eq!(out.downloads, 2, "the launcher and the vanilla jar");
    assert!(
        !out.resolved.bake_offline(),
        "the launcher downloads its libraries"
    );
    assert!(
        out.resolved
            .artifacts
            .iter()
            .all(|a| a.role != ArtifactRole::Seed)
    );
    assert_eq!(out.resolved.server.libraries.len(), 7);
    assert!(t.urls().contains(&DOC_URL.to_owned()));
    // Locked: no network.
    let again = resolve(&e, Fake::with(vec![]), &recipe(FABRIC), Some(&out.lock), true).unwrap();
    assert_eq!(again.lock, out.lock);
    // A pinned loader is not looked up in the loader list.
    let e = env();
    let mut routes = fabric_routes();
    routes.retain(|(u, _)| *u != fabric::versions_url(fabric::META, "loader"));
    let pinned = resolve(
        &e,
        Fake::with(routes),
        &recipe("[server]\ntype = \"fabric@26.3+0.20.1\"\ninstaller = \"1.1.2\"\neula = true\n"),
        None,
        false,
    )
    .unwrap();
    assert_eq!(pinned.lock.server, out.lock.server);
}

const FABRIC_PINNED: &str = "[server]\ntype = \"fabric@26.3+0.20.1\"\ninstaller = \"1.1.2\"\neula = true\n";

#[test]
fn a_pinned_fabric_build_in_the_store_resolves_with_no_network() {
    let e = env();
    let pinned = recipe(FABRIC_PINNED);
    let first = resolve(&e, Fake::with(fabric_routes()), &pinned, None, false).unwrap();
    assert_eq!(first.downloads, 2, "the launcher and the vanilla jar");
    let t = Fake::unreachable();
    let again = resolve(&e, t.clone(), &pinned, None, false).unwrap();
    assert!(t.urls().is_empty(), "{:?}", t.urls());
    assert_eq!((&again.lock, again.downloads), (&first.lock, 0));
    // The launcher's pin must match, offline as online.
    let pin = |sha: Sha256Hex| recipe(&format!("{FABRIC_PINNED}sha256 = \"{sha}\"\n"));
    let t = Fake::unreachable();
    resolve(&e, t.clone(), &pin(Sha256Hex::of(LAUNCHER)), None, false).unwrap();
    let err = resolve(&e, t.clone(), &pin(Sha256Hex([7; 32])), None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        &format!(
            "server.sha256: the recipe pins {}, but the Fabric launcher is {}",
            Sha256Hex([7; 32]),
            Sha256Hex::of(LAUNCHER)
        ),
    );
    assert!(t.urls().is_empty(), "{:?}", t.urls());
    // Without a pinned installer Fabric Meta is asked which one is newest, and nothing more.
    let t = Fake::with(fabric_routes());
    let latest = resolve(&e, t.clone(), &recipe(FABRIC), None, false).unwrap();
    assert_eq!((&latest.lock.server, latest.downloads), (&first.lock.server, 0));
    let m = fabric::META;
    assert_eq!(
        t.urls(),
        [
            fabric::versions_url(m, "game"),
            fabric::versions_url(m, "loader"),
            fabric::pair_url(m, "26.3", "0.20.1"),
            fabric::versions_url(m, "installer"),
        ]
    );
    // A pin the build's launcher doesn't match is refused there too.
    let err = resolve(
        &e,
        Fake::with(fabric_routes()),
        &recipe(&format!("{FABRIC}sha256 = \"{}\"\n", Sha256Hex([7; 32]))),
        None,
        false,
    )
    .unwrap_err();
    assert_err(&err, ErrorCode::RecipeInvalid, "but the Fabric launcher is");
}

#[test]
fn mojangs_jar_in_the_store_is_found_by_its_sha1() {
    let e = env();
    resolve(&e, Fake::with(fabric_routes()), &recipe(FABRIC), None, false).unwrap();
    // Another build on the same game: the launcher is new, the vanilla jar is not downloaded.
    std::fs::remove_dir_all(e.store.servers_index_dir()).unwrap();
    std::fs::remove_file(e.store.blob(&Sha256Hex::of(LAUNCHER))).unwrap();
    let t = Fake::with(fabric_routes());
    let out = resolve(&e, t.clone(), &recipe(FABRIC), None, false).unwrap();
    assert_eq!(out.downloads, 1);
    assert!(t.urls().contains(&launcher_url()));
    assert!(!t.urls().contains(&VANILLA_URL.to_owned()));
    assert_eq!(out.lock.server.vanilla.unwrap().sha256, Sha256Hex::of(VANILLA));
}

#[test]
fn fabric_refuses_unknown_and_unstable_versions() {
    let e = env();
    let m = fabric::META;
    let cases: Vec<(&str, Routes, &str)> = vec![
        (
            "[server]\ntype = \"fabric@99.9\"\neula = true\n",
            vec![],
            "server.type: Fabric has no game version \"99.9\"",
        ),
        (
            "[server]\ntype = \"fabric@26.4-rc-2\"\neula = true\n",
            vec![],
            "server.type: Fabric game version 26.4-rc-2 is not stable (Propel runs stable ones)",
        ),
        (
            // HTTP 400 `[]`: Meta knows no loader for the game.
            "[server]\ntype = \"fabric@26.4\"\neula = true\n",
            vec![(
                fabric::pair_url(m, "26.4", "0.20.1"),
                vec![Reply::Ok(
                    400,
                    vec![],
                    golden("fabric/versions-loader-9.9.json").into_bytes(),
                )],
            )],
            "server.type: Fabric has no loader for Minecraft 26.4",
        ),
        (
            // HTTP 400 plain text: an unknown loader.
            "[server]\ntype = \"fabric@26.3+0.0.0\"\neula = true\n",
            vec![(
                fabric::pair_url(m, "26.3", "0.0.0"),
                vec![Reply::Ok(
                    400,
                    vec![],
                    golden("fabric/versions-loader-26.3-0.0.0.json").into_bytes(),
                )],
            )],
            "server.type: Fabric loader \"0.0.0\" for 26.3: no loader version found for 0.0.0",
        ),
        (
            "[server]\ntype = \"fabric@26.3+0.20.0\"\neula = true\n",
            vec![(
                fabric::pair_url(m, "26.3", "0.20.0"),
                vec![ok(golden("fabric/versions-loader-26.3-0.20.1.json")
                    .replacen("\"stable\": true", "\"stable\": false", 1)
                    .as_bytes())],
            )],
            "server.type: Fabric loader 0.20.0 is not stable (Propel runs stable ones)",
        ),
        (
            FABRIC,
            vec![(fabric::versions_url(m, "loader"), vec![ok(b"[]")])],
            "Fabric Meta lists no stable loader",
        ),
        (
            "[server]\ntype = \"fabric@26.3\"\ninstaller = \"1.1.1\"\neula = true\n",
            vec![],
            "server.type: Fabric installer 1.1.1 is not stable (Propel runs stable ones)",
        ),
        (
            "[server]\ntype = \"fabric@26.3\"\ninstaller = \"9.9.9\"\neula = true\n",
            vec![],
            "server.type: Fabric has no installer \"9.9.9\"",
        ),
    ];
    for (text, over, needle) in cases {
        let err = resolve(&e, routes_with(fabric_routes(), over), &recipe(text), None, false).unwrap_err();
        assert_err(&err, ErrorCode::RecipeInvalid, needle);
    }
    let err = resolve(
        &e,
        routes_with(
            fabric_routes(),
            vec![(fabric::pair_url(m, "26.3", "0.20.1"), vec![status(403)])],
        ),
        &recipe(FABRIC),
        None,
        false,
    )
    .unwrap_err();
    assert_err(&err, ErrorCode::DownloadFailed, "HTTP 403");
}

#[test]
fn fabric_and_mojang_responses_are_verified() {
    let e = env();
    let m = fabric::META;
    let doc = mojang_doc();
    let no_server = doc.replace("\"server\": {", "\"server_mappings_x\": {");
    let gone = mojang_manifest(&doc).replace("\"id\": \"26.3\"", "\"id\": \"26.3-gone\"");
    let bad_sha1 = doc.replace(&sha1_hex(VANILLA), "not-a-sha1");
    let cases: Vec<(Routes, ErrorCode, &str)> = vec![
        (
            vec![(fabric::versions_url(m, "game"), vec![status(403)])],
            ErrorCode::DownloadFailed,
            "HTTP 403",
        ),
        (
            vec![
                (
                    mojang::MANIFEST.into(),
                    vec![ok(mojang_manifest(&bad_sha1).as_bytes())],
                ),
                (DOC_URL.into(), vec![ok(bad_sha1.as_bytes())]),
            ],
            ErrorCode::DownloadFailed,
            "\"not-a-sha1\" is not a sha1",
        ),
        (
            vec![(
                fabric::sidecar_url(fabric::MAVEN, "net.fabricmc:fabric-loader:0.20.1").unwrap(),
                vec![ok(b"nope")],
            )],
            ErrorCode::DownloadFailed,
            "unexpected Maven .sha256 sidecar \"nope\"",
        ),
        (
            vec![(
                fabric::server_json_url(m, "26.3", "0.20.1"),
                vec![ok(golden("fabric/loader-26.3-0.20.1-server-json.json")
                    .replace("\"org.ow2.asm:asm:9.10.1\"", "\"org.ow2.asm/asm\"")
                    .as_bytes())],
            )],
            ErrorCode::DownloadFailed,
            "library \"org.ow2.asm/asm\" is not Maven coordinates",
        ),
        (
            vec![(fabric::versions_url(m, "game"), vec![ok(b"{}")])],
            ErrorCode::DownloadFailed,
            "unexpected Fabric Meta versions response",
        ),
        (
            // The version document must be the one the manifest names.
            vec![(
                mojang::MANIFEST.into(),
                vec![ok(golden("mojang/version_manifest_v2.json").as_bytes())],
            )],
            ErrorCode::DownloadFailed,
            "the version document's sha1 is not the manifest's",
        ),
        (
            vec![(mojang::MANIFEST.into(), vec![ok(gone.as_bytes())])],
            ErrorCode::RecipeInvalid,
            "server.type: Mojang has no Minecraft version \"26.3\"",
        ),
        (
            vec![
                (
                    mojang::MANIFEST.into(),
                    vec![ok(mojang_manifest(&no_server).as_bytes())],
                ),
                (DOC_URL.into(), vec![ok(no_server.as_bytes())]),
            ],
            ErrorCode::RecipeInvalid,
            "server.type: Minecraft 26.3 has no server download",
        ),
        (
            // Same size, other bytes: Mojang's sha1 refuses them.
            vec![(VANILLA_URL.into(), vec![ok(b"FAKE VANILLA JAR")])],
            ErrorCode::DownloadFailed,
            "sha1 mismatch",
        ),
    ];
    for (over, code, needle) in cases {
        let err = resolve(
            &e,
            routes_with(fabric_routes(), over),
            &recipe(FABRIC),
            None,
            false,
        )
        .unwrap_err();
        assert_err(&err, code, needle);
    }
    assert!(!e.store.blob(&Sha256Hex::of(b"FAKE VANILLA JAR")).exists());
    // The recipe's sha256 pins the launcher.
    let pinned = recipe(&format!("{FABRIC}sha256 = \"{}\"\n", Sha256Hex([7; 32])));
    let err = resolve(&e, Fake::with(fabric_routes()), &pinned, None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        &format!(
            "server.sha256: the recipe pins {}, but the Fabric launcher is {}",
            Sha256Hex([7; 32]),
            Sha256Hex::of(LAUNCHER)
        ),
    );
}

#[test]
fn fabric_mods_are_fabrics_for_the_game_version() {
    let e = env();
    // Modrinth is asked for Fabric mods of this game version.
    let url = modrinth::versions_url_for(MODRINTH, "lithium", &modrinth::FABRIC_LOADERS, &["26.3"]);
    assert!(
        url.ends_with("loaders=%5B%22fabric%22%5D&game_versions=%5B%2226.3%22%5D"),
        "{url}"
    );
    let t = routes_with(fabric_routes(), vec![(url, vec![status(404)])]);
    let err = resolve(
        &e,
        t,
        &recipe(&format!("{FABRIC}mods = [\"modrinth:lithium@0.15.0\"]\n")),
        None,
        false,
    )
    .unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "mods[0]: Modrinth has no project \"lithium\"",
    );

    // URL and path mods land under mods/.
    std::fs::create_dir_all(e.dir.join("mods")).unwrap();
    std::fs::write(e.dir.join("mods/local.jar"), b"local mod").unwrap();
    let remote_mod = b"remote mod";
    let text = format!(
        "{FABRIC}mods = [\"./mods\"]\n[[mods]]\nsource = \"url\"\nurl = \"https://e.org/m/Lith-1.0.jar\"\nsha256 = \"{}\"\n",
        Sha256Hex::of(remote_mod)
    );
    // `mods = [...]` under [server] and [[mods]] tables can't mix; spell both as tables.
    let text = text.replace(
        "mods = [\"./mods\"]\n",
        "[[mods]]\nsource = \"path\"\npath = \"./mods\"\n",
    );
    let r = recipe(&text);
    let t = routes_with(
        fabric_routes(),
        vec![("https://e.org/m/Lith-1.0.jar".into(), vec![ok(remote_mod)])],
    );
    let out = resolve(&e, t, &r, None, false).unwrap();
    let dests: Vec<&str> = out.lock.mods.iter().map(LockedPlugin::dest).collect();
    assert_eq!(dests, ["mods/Lith-1.0.jar", "mods/local.jar"]);
    assert!(out.lock.plugins.is_empty());
    assert!(has_artifact(
        &out.resolved,
        ArtifactRole::Mod,
        "mods/local.jar",
        Sha256Hex::of(b"local mod")
    ));
    // A client's path mods are uploaded like plugins.
    let rem = remote();
    let inputs = UploadedInputs {
        mods: [(
            0,
            vec![propel_proto::api::UploadedFile {
                name: "local.jar".into(),
                sha256: upload(&rem, b"local mod"),
            }],
        )]
        .into(),
        ..UploadedInputs::default()
    };
    let t = routes_with(
        fabric_routes(),
        vec![("https://e.org/m/Lith-1.0.jar".into(), vec![ok(remote_mod)])],
    );
    let got = resolve_uploaded(&rem, t, &r, None, false, Some(&inputs)).unwrap();
    assert_eq!(got.lock, out.lock);
    let t = routes_with(
        fabric_routes(),
        vec![("https://e.org/m/Lith-1.0.jar".into(), vec![ok(remote_mod)])],
    );
    let err = resolve_uploaded(&rem, t, &r, None, false, Some(&UploadedInputs::default())).unwrap_err();
    assert_err(&err, ErrorCode::InvalidArgument, "inputs.mods[0]: missing");
    // A lock missing the mod is refused with --locked.
    let mut stale = out.lock.clone();
    stale.mods.clear();
    let err = resolve(&e, Fake::with(vec![]), &r, Some(&stale), true).unwrap_err();
    assert!(
        err.to_string().contains("mods/Lith-1.0.jar is not locked"),
        "{err}"
    );
}

// ---- custom jars -------------------------------------------------------------------------------

const FORK: &[u8] = b"my paper fork";

#[test]
fn a_custom_jar_is_the_recipes_own_file_or_its_upload() {
    let e = env();
    std::fs::write(e.dir.join("fork.jar"), FORK).unwrap();
    let r = recipe("[server]\ntype = \"paper\"\njar = \"fork.jar\"\neula = true\n");
    let out = resolve(&e, Fake::with(vec![]), &r, None, false).unwrap();
    let s = &out.lock.server;
    assert_eq!(
        (&s.kind, s.version.as_str(), s.jar.as_deref(), s.url.as_str()),
        (&ServerType::Paper, "", Some("fork.jar"), "")
    );
    assert_eq!(s.sha256, Sha256Hex::of(FORK));
    assert!(s.vanilla.is_none(), "a custom jar is not seeded by Propel");
    assert_eq!(out.downloads, 0);
    assert!(has_artifact(
        &out.resolved,
        ArtifactRole::ServerJar,
        "paper.jar",
        Sha256Hex::of(FORK)
    ));
    assert!(
        !out.resolved.bake_offline(),
        "an unseeded custom Paper jar may patch online"
    );
    let again = resolve(&e, Fake::with(vec![]), &r, Some(&out.lock), true).unwrap();
    assert!(!again.lock_changed);
    // Another jar at the same path is a lock change.
    std::fs::write(e.dir.join("fork.jar"), b"rebuilt fork").unwrap();
    let err = resolve(&e, Fake::with(vec![]), &r, Some(&out.lock), true).unwrap_err();
    assert!(err.to_string().contains("server: locked jar fork.jar ("), "{err}");
    std::fs::write(e.dir.join("fork.jar"), FORK).unwrap();

    // The recipe's sha256 pins it.
    let pinned = recipe(&format!(
        "[server]\ntype = \"paper\"\njar = \"fork.jar\"\nsha256 = \"{}\"\neula = true\n",
        Sha256Hex([7; 32])
    ));
    let err = resolve(&e, Fake::with(vec![]), &pinned, None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        &format!(
            "server.sha256: the recipe pins {}, but server.jar \"fork.jar\" is {}",
            Sha256Hex([7; 32]),
            Sha256Hex::of(FORK)
        ),
    );
    let missing = recipe("[server]\ntype = \"paper\"\njar = \"plugins\"\neula = true\n");
    let err = resolve(&e, Fake::with(vec![]), &missing, None, false).unwrap_err();
    assert_err(&err, ErrorCode::RecipeInvalid, "server.jar: ");
    assert!(err.to_string().contains("is not a file"), "{err}");

    // Uploaded: the same lock; missing or never uploaded, an invalid argument.
    let rem = remote();
    let inputs = UploadedInputs {
        server_jar: Some(upload(&rem, FORK)),
        ..UploadedInputs::default()
    };
    let got = resolve_uploaded(&rem, Fake::with(vec![]), &r, None, false, Some(&inputs)).unwrap();
    assert_eq!(got.lock, out.lock);
    for (inputs, needle) in [
        (UploadedInputs::default(), "inputs.server_jar: missing"),
        (
            UploadedInputs {
                server_jar: Some(Sha256Hex::of(b"never").to_string()),
                ..UploadedInputs::default()
            },
            "inputs.server_jar: blob sha256:",
        ),
    ] {
        let err = resolve_uploaded(&rem, Fake::with(vec![]), &r, None, false, Some(&inputs)).unwrap_err();
        assert_err(&err, ErrorCode::InvalidArgument, needle);
    }
}

#[test]
fn a_custom_url_is_downloaded_with_its_seed_files() {
    let e = env();
    let server = b"a vanilla server jar";
    let lib = b"a library it needs";
    let text = format!(
        "[server]\ntype = \"vanilla\"\nurl = \"https://e.org/server.jar\"\nsha256 = \"{}\"\neula = true\n\
         seed_files = [{{ dest = \"./libraries//x.jar\", url = \"https://e.org/x.jar\", sha256 = \"{}\" }}]\n",
        Sha256Hex::of(server),
        Sha256Hex::of(lib)
    );
    let r = recipe(&text);
    let t = Fake::with(vec![
        ("https://e.org/server.jar".into(), vec![ok(server)]),
        ("https://e.org/x.jar".into(), vec![ok(lib)]),
    ]);
    let out = resolve(&e, t, &r, None, false).unwrap();
    assert_eq!(out.downloads, 2);
    let s = &out.lock.server;
    assert_eq!(
        (&s.kind, s.jar.as_deref(), s.url.as_str(), s.sha256),
        (
            &ServerType::Vanilla,
            None,
            "https://e.org/server.jar",
            Sha256Hex::of(server)
        )
    );
    assert!(has_artifact(
        &out.resolved,
        ArtifactRole::Seed,
        "libraries/x.jar",
        Sha256Hex::of(lib)
    ));
    assert!(out.resolved.bake_offline());
    // Both are blobs now: no network the second time.
    let again = resolve(&e, Fake::with(vec![]), &r, Some(&out.lock), true).unwrap();
    assert_eq!((again.lock.clone(), again.downloads), (out.lock.clone(), 0));
    // A seed whose bytes are not its sha256 is discarded.
    let e = env();
    let t = Fake::with(vec![
        ("https://e.org/server.jar".into(), vec![ok(server)]),
        ("https://e.org/x.jar".into(), vec![ok(b"tampered")]),
    ]);
    let err = resolve(&e, t, &r, None, false).unwrap_err();
    assert_eq!(err.code(), ErrorCode::DownloadFailed);
    assert!(!e.store.blob(&Sha256Hex::of(b"tampered")).exists());
}

// ---- Paperclips --------------------------------------------------------------------------------

fn paper_with(jar: &[u8]) -> Arc<Fake> {
    Fake::with(vec![
        (
            stable_url(),
            vec![ok(fill_for(
                "fill/paper-26.3-builds-stable.json",
                REAL_PAPER_SHA,
                55_322_066,
                jar,
            )
            .as_bytes())],
        ),
        (REAL_PAPER_URL.into(), vec![ok(jar)]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
    ])
}

#[test]
fn a_paperclip_must_name_the_vanilla_jar_propel_seeds() {
    let e = env();
    let r = recipe("[server]\ntype = \"paper@26.3\"\neula = true\n");
    let plain = crate::jar::tests::zip(&[("tag", b"x", false)]);
    let err = resolve(&e, paper_with(&plain), &r, None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::DownloadFailed,
        "the jar has no META-INF/download-context (not a Paperclip)",
    );
    assert!(err.to_string().contains(REAL_PAPER_URL), "{err}");
    let ctx = format!("{}\t{VANILLA_URL}\tmojang_26.2.jar\n", Sha256Hex::of(VANILLA));
    let other = crate::jar::tests::zip(&[(crate::jar::DOWNLOAD_CONTEXT, ctx.as_bytes(), true)]);
    let err = resolve(&e, paper_with(&other), &r, None, false).unwrap_err();
    assert_err(
        &err,
        ErrorCode::DownloadFailed,
        "its download context names \"mojang_26.2.jar\", not the cache/mojang_26.3.jar Propel seeds",
    );
    let err = resolve(&e, paper_with(b"not a zip"), &r, None, false).unwrap_err();
    assert_eq!(err.code(), ErrorCode::DownloadFailed, "{err}");
}

#[test]
fn a_lock_from_before_the_vanilla_seed_is_updated_offline_and_refused_when_locked() {
    let e = env();
    let r = recipe("[server]\ntype = \"paper@26.3\"\neula = true\n");
    let first = resolve(&e, online(), &r, None, false).unwrap();
    let mut old = first.lock.clone();
    old.server.vanilla = None;
    // The vanilla entry is derived from the jar in the store: no network.
    let out = resolve(&e, Fake::with(vec![]), &r, Some(&old), false).unwrap();
    assert!(out.lock_changed);
    assert_eq!(out.lock, first.lock);
    let err = resolve(&e, Fake::with(vec![]), &r, Some(&old), true).unwrap_err();
    assert_err(
        &err,
        ErrorCode::RecipeInvalid,
        "server: paper@26.3#273 — its vanilla jar or libraries changed",
    );
}

#[test]
fn lock_diffs_name_server_mod_and_secret_changes() {
    let e = env();
    let base = resolve(&e, online(), &full_recipe(), None, false).unwrap().lock;
    let mut b = base.clone();
    b.server.vanilla.as_mut().unwrap().sha256 = Sha256Hex([3; 32]);
    assert_eq!(
        lock_diff(&base, &b),
        "server: paper@26.3#273 — its vanilla jar or libraries changed"
    );
    let mut b = base.clone();
    b.server.sha256 = Sha256Hex([3; 32]);
    assert_eq!(
        lock_diff(&base, &b),
        format!(
            "server: locked paper@26.3#273 ({}), now paper@26.3#273 ({})",
            base.server.sha256,
            Sha256Hex([3; 32])
        )
    );
    let m = |sha: u8| LockedPlugin::Url {
        url: "https://e.org/m.jar".into(),
        dest: "mods/m.jar".into(),
        sha256: Sha256Hex([sha; 32]),
    };
    let mut a = base.clone();
    let mut b = base.clone();
    b.mods.push(m(1));
    assert_eq!(lock_diff(&a, &b), "mods/m.jar is not locked");
    assert_eq!(
        lock_diff(&b, &a),
        "mods/m.jar is locked but no longer in the recipe"
    );
    a.mods.push(m(2));
    assert_eq!(
        lock_diff(&a, &b),
        format!(
            "mods/m.jar: locked sha256 {}, now {}",
            Sha256Hex([2; 32]),
            Sha256Hex([1; 32])
        )
    );
    let mut b = base.clone();
    b.secret = Some(LockedSecret {
        path: "s".into(),
        sha256: Sha256Hex([4; 32]),
    });
    assert_eq!(
        lock_diff(&base, &b),
        "server.velocity.forwarding_secret_file: the secret changed"
    );
}

// ---- the client's uploads ----------------------------------------------------------------------

#[test]
fn a_clients_mods_jar_and_secret_are_uploaded_and_resolve_alike() {
    let e = env();
    std::fs::create_dir_all(e.dir.join("mods")).unwrap();
    std::fs::write(e.dir.join("mods/local.jar"), b"local mod").unwrap();
    std::fs::write(e.dir.join("fork.jar"), FORK).unwrap();
    std::fs::write(e.dir.join("secret.txt"), SECRET).unwrap();
    let scratch = e.dir.join("scratch");

    // A Fabric recipe's path mods.
    let fabric = recipe(&format!("{FABRIC}mods = [\"./mods\"]\n"));
    let l = uploads::local_inputs(&fabric, &e.dir, Some("proj/propel.toml"), &scratch).unwrap();
    assert_eq!(l.inputs.mods[&0].len(), 1);
    assert_eq!(l.inputs.mods[&0][0].name, "local.jar");
    assert!(l.inputs.plugins.is_empty());
    assert!(
        l.uploads
            .iter()
            .any(|u| u.what == "mods[0] local.jar" && u.bytes == 9)
    );
    let want = resolve(&e, Fake::with(fabric_routes()), &fabric, None, false)
        .unwrap()
        .lock;
    let rem = remote();
    for u in &l.uploads {
        e_ingest(&rem, &u.path);
    }
    let got = resolve_uploaded(
        &rem,
        Fake::with(fabric_routes()),
        &fabric,
        None,
        false,
        Some(&l.inputs),
    )
    .unwrap();
    assert_eq!(got.lock, want);

    // A custom jar.
    let custom = recipe("[server]\ntype = \"paper\"\njar = \"fork.jar\"\neula = true\n");
    let l = uploads::local_inputs(&custom, &e.dir, None, &scratch).unwrap();
    assert!(!l.is_empty());
    assert_eq!(l.inputs.server_jar, Some(Sha256Hex::of(FORK).to_string()));
    assert_eq!(l.uploads.len(), 1);
    assert_eq!(l.uploads[0].what, "server.jar fork.jar");

    // Velocity's forwarding secret; a jar and a secret with the same bytes upload once.
    let velocity = recipe(
        "[server]\ntype = \"velocity\"\njar = \"fork.jar\"\n[server.velocity]\nforwarding_secret_file = \"secret.txt\"\n",
    );
    let l = uploads::local_inputs(&velocity, &e.dir, None, &scratch).unwrap();
    assert_eq!(
        l.inputs.forwarding_secret,
        Some(Sha256Hex::of(SECRET).to_string())
    );
    assert_eq!(l.inputs.server_jar, Some(Sha256Hex::of(FORK).to_string()));
    assert!(
        l.uploads
            .iter()
            .any(|u| u.what == "server.velocity.forwarding_secret_file secret.txt")
    );
    std::fs::write(e.dir.join("secret.txt"), FORK).unwrap();
    let l = uploads::local_inputs(&velocity, &e.dir, None, &scratch).unwrap();
    assert_eq!(l.uploads.len(), 1, "{:?}", l.uploads);
    assert_eq!(l.inputs.forwarding_secret, l.inputs.server_jar);
    // A managed recipe with no local inputs has nothing to upload.
    let l = uploads::local_inputs(&recipe(FABRIC), &e.dir, None, &scratch).unwrap();
    assert!(l.is_empty());

    // Not a file: the field, the path.
    std::fs::create_dir_all(e.dir.join("dir.jar")).unwrap();
    for (text, needle) in [
        (
            "[server]\ntype = \"paper\"\njar = \"dir.jar\"\neula = true\n".to_owned(),
            "server.jar: ",
        ),
        (
            "[server]\ntype = \"velocity@3.5.1\"\n[server.velocity]\nforwarding_secret_file = \"dir.jar\"\n"
                .to_owned(),
            "server.velocity.forwarding_secret_file: ",
        ),
    ] {
        let err =
            uploads::local_inputs(&recipe(&text), &e.dir, Some("proj/propel.toml"), &scratch).unwrap_err();
        assert_err(&err, ErrorCode::RecipeInvalid, needle);
        assert!(err.to_string().contains("dir.jar is not a file"), "{err}");
        assert!(err.to_string().contains("proj/propel.toml"), "{err}");
    }
    let err = uploads::local_inputs(
        &recipe("[server]\ntype = \"paper\"\njar = \"missing.jar\"\neula = true\n"),
        &e.dir,
        None,
        &scratch,
    )
    .unwrap_err();
    assert_err(&err, ErrorCode::RecipeInvalid, "server.jar: \"missing.jar\":");
}

fn e_ingest(e: &Env, path: &std::path::Path) {
    let f = std::fs::File::open(path).unwrap();
    e.store.ingest(f, &crate::store::Check::default()).unwrap();
}
