use super::*;
use crate::ctx::HostSnapshot;
use propel_core::digest::Sha256Hex;
use propel_core::manifest::{HotTier, ImageRole};
use propel_core::store::{self, Store};
use propel_proto::{ErrorBody, ErrorCode};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const PAGE: usize = 2 << 20;

struct Fx {
    dir: tempfile::TempDir,
}

struct Run {
    code: u8,
    out: String,
    err: String,
}

impl Fx {
    fn new() -> Fx {
        Fx {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn ctx(&self) -> Ctx {
        let probe: HostSnapshot = crate::ctx::load_fake_probe(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../propel-core/tests/golden/fake-probe/azure-hyperv-nested.json"
        )))
        .unwrap();
        Ctx {
            fake_probe: Some(probe),
            propel_home: self.dir.path().join("home"),
            system: propel_core::setup::SystemPaths {
                sysroot: self.dir.path().join("sys"),
            },
            runner: Box::new(propel_core::setup::RealRunner),
            transport: Arc::new(propel_core::assets::download::UreqTransport::default()),
            // Not root: the hot tier stays plain directories under the temp run dir.
            is_root: false,
            exe: PathBuf::from("/usr/local/bin/propel"),
            sudo_user: None,
            payload: propel_core::assets::GuestPayload::embedded,
            provider: None,
            instances_dir: self.dir.path().join("instances"),
            run_dir: self.dir.path().join("run"),
        }
    }

    fn store(&self) -> Store {
        self.ctx().store()
    }

    fn run(&self, args: &[&str]) -> Run {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let argv = std::iter::once("propel").chain(args.iter().copied());
        let code = crate::run_with(argv, || Ok(self.ctx()), &mut out, &mut err);
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    /// Commits a ready snapshot with a tmpfs hot tier and (optionally) a disk tier.
    fn snapshot(&self, name: &str, disk: bool) -> Manifest {
        let s = self.store();
        let golden = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../propel-core/tests/golden/manifest-v1.json"
        ))
        .unwrap();
        let mut m = Manifest::from_json(&golden).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        m.id = store::snapshot_id();
        m.name = Some(name.to_owned());
        m.created_at = jiff::Timestamp::now();
        m.expires_at = m.created_at + jiff::SignedDuration::from_hours(24);
        for img in &mut m.artifacts.images {
            let p = self.dir.path().join(format!("{}.ext4", img.role));
            std::fs::write(&p, img.role.as_str()).unwrap();
            img.path = p.to_string_lossy().into_owned();
            img.sha256 = Sha256Hex::of(img.role.as_str().as_bytes());
            img.bytes = img.role.as_str().len() as u64;
        }
        assert_eq!(m.artifacts.images[1].role, ImageRole::Server);
        let staging = s.snapshot_staging(&store::op_id());
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join(store::VMSTATE), b"vm").unwrap();
        m.artifacts.vmstate.sha256 = Sha256Hex::of(b"vm");
        m.artifacts.vmstate.bytes = 2;
        let mut mem = vec![0u8; 2 * PAGE];
        mem[..PAGE].fill(9);
        let hot = s.shm_hot(&m.id);
        std::fs::create_dir_all(hot.parent().unwrap()).unwrap();
        std::fs::write(&hot, &mem).unwrap();
        m.artifacts.mem.bytes = mem.len() as u64;
        m.artifacts.mem.nonzero_bytes = PAGE as u64;
        m.artifacts.mem.tiers.hot = Some(HotTier {
            kind: HotKind::Tmpfs,
            path: hot.to_string_lossy().into_owned(),
            extra: Default::default(),
        });
        m.artifacts.mem.tiers.disk = None;
        m.seal().unwrap();
        snapshots::commit(&s, &staging, &m).unwrap();
        if disk {
            snapshots::write_disk_tier(&s, &mut m, &hot).unwrap();
        }
        m
    }
}

fn json(s: &str) -> Value {
    serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {s}"))
}

fn err_body(r: &Run) -> ErrorBody {
    serde_json::from_str(r.err.trim()).unwrap_or_else(|e| panic!("not an error body ({e}): {}", r.err))
}

#[test]
fn ls_and_inspect_show_tiers_in_both_formats() {
    let fx = Fx::new();
    let r = fx.run(&["snapshots", "ls"]);
    assert_eq!(
        (r.code, r.out.as_str()),
        (0, "No snapshots. `propel build` makes one.\n"),
        "{}",
        r.err
    );
    assert_eq!(json(&fx.run(&["--json", "snapshots", "ls"]).out), json("[]"));

    let a = fx.snapshot("lp-demo", true);
    let b = fx.snapshot("mem-only", false);
    let r = fx.run(&["snapshots", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert!(
        lines[0].starts_with("ID ") && lines[0].contains("ELIGIBLE"),
        "{}",
        r.out
    );
    assert!(
        lines[1].starts_with(&a.id) && lines[1].contains("lp-demo"),
        "{}",
        r.out
    );
    assert!(
        lines[1].contains("paper 26.3 #273") && lines[1].contains("2048M"),
        "{}",
        r.out
    );
    assert!(
        lines[1].contains("tmpfs") && lines[1].contains("ready"),
        "{}",
        r.out
    );
    assert!(
        lines[2].contains("mem-only") && lines[2].contains(" – "),
        "{}",
        r.out
    );
    let rows = json(&fx.run(&["--json", "snapshots", "ls"]).out);
    assert_eq!(rows[0]["id"], a.id.as_str());
    assert_eq!(rows[0]["hot"], "present");
    assert_eq!(rows[0]["disk"], "ready");
    assert_eq!(rows[1]["disk"], Value::Null);
    // No Linux host with runtime assets here: eligibility is unknown.
    assert_eq!(rows[0]["eligible"], Value::Null);

    let r = fx.run(&["snapshots", "inspect", "lp-demo"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .starts_with(&format!("{} (lp-demo)  ready, not eligible here\n", a.id)),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("  server    paper 26.3 #273 (protocol 777)"),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("  hot       tmpfs") && r.out.contains("(present)"),
        "{}",
        r.out
    );
    assert!(r.out.contains("  disk      ready"), "{}", r.out);
    assert!(r.out.contains("  ✗ host (Unsupported)"), "{}", r.out);
    let j = json(&fx.run(&["--json", "snapshots", "inspect", &b.id[..20]]).out);
    assert_eq!(j["id"], b.id.as_str());
    assert_eq!(j["schema"], "propel.snapshot/v1");
    assert_eq!(j["eligible"], false);
    assert_eq!(j["ineligible_reasons"][0]["field"], "host");

    let r = fx.run(&["--json", "snapshots", "inspect", "nope"]);
    assert_eq!(r.code, 5);
    assert_eq!(err_body(&r).error.code, ErrorCode::NotFound);
}

#[test]
fn warm_rehydrates_and_names_a_corrupt_chunk() {
    let fx = Fx::new();
    let m = fx.snapshot("lp-demo", true);
    let hot = PathBuf::from(&m.artifacts.mem.tiers.hot.as_ref().unwrap().path);
    let want = std::fs::read(&hot).unwrap();
    std::fs::remove_file(&hot).unwrap();
    assert!(fx.run(&["snapshots", "ls"]).out.contains("evicted"));
    assert!(
        fx.run(&["snapshots", "inspect", "lp-demo"])
            .out
            .contains("evicted: `propel snapshots warm`")
    );

    let r = fx.run(&["--json", "snapshots", "warm", "lp-demo"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let j = json(&r.out);
    assert_eq!(j["rehydrated"], true);
    assert_eq!(j["verified_chunks"], 1);
    assert!(j["timings_ms"]["warm"].as_f64().unwrap() >= 0.0);
    assert!(j["timings_ms"]["verify"].as_f64().is_some());
    assert_eq!(std::fs::read(&hot).unwrap(), want, "byte for byte");
    let r = fx.run(&["snapshots", "warm", "lp-demo"]);
    assert_eq!(
        r.out,
        format!("{} is already hot ({}); 1 chunks verified\n", m.id, hot.display())
    );

    // Corrupt the only chunk, evict, warm: restore_failed naming chunk 0.
    let chunks = fx.store().snapshot_dir(&m.id).join(store::MEM_CHUNKS);
    let mut b = std::fs::read(&chunks).unwrap();
    b[3] ^= 0x40;
    propel_core::fsx::chmod(&chunks, 0o644).unwrap();
    std::fs::write(&chunks, &b).unwrap();
    std::fs::remove_file(&hot).unwrap();
    let r = fx.run(&["--json", "snapshots", "warm", &m.id]);
    let e = err_body(&r);
    assert_eq!(e.error.code, ErrorCode::RestoreFailed, "{}", r.err);
    assert!(
        e.error.message.contains("chunk 0 (mem.chunks offset 0)"),
        "{}",
        e.error.message
    );
    assert_eq!(r.code, ErrorCode::RestoreFailed.exit_code());
    assert!(!hot.exists());
    let r = fx.run(&["snapshots", "warm", &m.id]);
    assert!(r.err.starts_with("error[restore_failed]: "), "{}", r.err);
}

#[test]
fn rm_and_prune() {
    let fx = Fx::new();
    let a = fx.snapshot("a", true);
    let b = fx.snapshot("b", false);
    let c = fx.snapshot("c", true);
    // b is memory-only; evicting it makes it unrestorable, so prune removes it.
    std::fs::remove_file(&b.artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    let leftover = fx.store().snapshot_staging("op_LEFT");
    std::fs::create_dir_all(&leftover).unwrap();

    let r = fx.run(&["--json", "snapshots", "prune", "--dry-run"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let j = json(&r.out);
    assert_eq!(j["dry_run"], true);
    let removed: Vec<&str> = j["removed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        removed.contains(&b.id.as_str()) && removed.contains(&"snapshots/.staging/op_LEFT"),
        "{removed:?}"
    );
    assert!(j["details"][0]["reason"].is_string());
    assert!(leftover.exists(), "dry run");

    let r = fx.run(&["snapshots", "prune"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.starts_with("Removed 2 item(s), "), "{}", r.out);
    assert!(r.out.contains("lost") && r.out.contains(&b.id), "{}", r.out);
    assert!(r.out.contains("2 snapshot(s) kept"), "{}", r.out);
    assert!(!leftover.exists());

    let r = fx.run(&["--json", "snapshots", "prune", "--stale"]);
    assert_eq!(r.code, 8);
    assert_eq!(err_body(&r).error.code, ErrorCode::EnvUnsupported);

    let r = fx.run(&[
        "snapshots",
        "prune",
        "--keep-last",
        "0",
        "--verify",
        "--expired",
        "-q",
    ]);
    assert_eq!((r.code, r.out.as_str()), (0, ""), "{}", r.err);
    assert!(
        json(&fx.run(&["--json", "snapshots", "ls"]).out)
            .as_array()
            .unwrap()
            .is_empty()
    );
    let _ = (a, c);

    let d = fx.snapshot("d", true);
    let r = fx.run(&["snapshots", "rm", "d"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.starts_with(&format!("Removed {} (", d.id)), "{}", r.out);
    let e = fx.snapshot("e", false);
    let j = json(&fx.run(&["--json", "snapshots", "rm", &e.id, "--force"]).out);
    assert_eq!(j["removed"][0], e.id.as_str());
    assert!(j["freed_bytes"].as_u64().unwrap() >= 2 * PAGE as u64);
    assert_eq!(fx.run(&["snapshots", "rm", "e", "-q"]).code, 5);
}

#[test]
fn a_held_store_lock_makes_rm_prune_and_warm_wait_their_turn() {
    let fx = Fx::new();
    fx.snapshot("a", true);
    let _build = fx.store().lock_shared().unwrap();
    for args in [
        &["snapshots", "rm", "a"][..],
        &["snapshots", "prune"],
        &["snapshots", "warm", "a"],
    ] {
        let r = fx.run(&[&["--json"], args].concat());
        assert_eq!(err_body(&r).error.code, ErrorCode::InUse, "{args:?}");
    }
    assert_eq!(fx.run(&["snapshots", "ls"]).code, 0, "ls takes no lock");
}

#[test]
fn formatting_helpers() {
    assert_eq!(human_bytes(10), "10 B");
    assert_eq!(human_bytes(5 << 20), "5 MiB");
    assert_eq!(human_bytes(1536 << 20), "1.5 GiB");
    assert_eq!(yes_no(Some(true)), "yes");
    assert_eq!(yes_no(Some(false)), "no");
    assert_eq!(yes_no(None), "?");
}
