use super::*;
use crate::remote::mem::MemStore;
use crate::remote::testkit::{self, ID};
use std::time::Instant;

fn remote(s: &Store, os: &Arc<MemStore>, retry: Duration) -> Arc<Remote> {
    Remote::with_retry(
        s,
        testkit::cfg(),
        os.clone(),
        "h_0123456789abcdef".into(),
        FetchPolicy::default(),
        false,
        retry,
    )
}

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn info_names_the_store_never_its_credentials() {
    let (_d, s) = testkit::store();
    let r = remote(&s, &Arc::new(MemStore::new()), RETRY_MIN);
    let i = r.info();
    assert_eq!(i.store, "https://objects.example.com/bkt");
    assert_eq!((i.prefix.as_str(), i.signed), ("pre", false));
    assert_eq!(i.host_id, "h_0123456789abcdef");
    assert_eq!((i.pushes_pending, i.leases), (0, 0));
    assert!(format!("{r:?}").contains("push_on_hibernate"));
    let plain = Remote::new(
        &s,
        testkit::cfg(),
        Arc::new(MemStore::new()),
        "h".into(),
        FetchPolicy::default(),
        true,
    );
    assert!(plain.push_on_hibernate);
}

#[test]
fn a_background_push_waits_for_the_disk_tier_then_uploads() {
    let (_d, s) = testkit::store();
    let mut m = testkit::commit(&s);
    let disk = m.artifacts.mem.tiers.disk.clone();
    snapshots::mark_disk_pending(&mut m);
    snapshots::write_manifest(&s, &m).unwrap();
    let os = Arc::new(MemStore::new());
    let r = remote(&s, &os, Duration::from_millis(5));
    r.push_later(ID);
    r.push_later(ID);
    assert_eq!(r.pushes_pending(), 1, "one job per snapshot");
    std::thread::sleep(Duration::from_millis(50));
    assert!(os.keys().is_empty(), "nothing before the disk tier");
    m.artifacts.mem.tiers.disk = disk;
    snapshots::write_manifest(&s, &m).unwrap();
    wait_for("the push", || r.pushes_pending() == 0);
    assert!(os.keys().iter().any(|k| k.ends_with("/manifest.json")));
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_some()
    );
}

#[test]
fn a_store_that_fails_is_retried_until_it_answers() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let os = Arc::new(MemStore::new());
    os.set_outage(true);
    let r = remote(&s, &os, Duration::from_millis(5));
    r.push_later(ID);
    wait_for("a few attempts", || os.log().len() >= 3);
    assert_eq!(r.pushes_pending(), 1, "still pending: busy()");
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_none(),
        "local stays authoritative"
    );
    os.set_outage(false);
    wait_for("the push", || r.pushes_pending() == 0);
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_some()
    );
}

#[test]
fn a_push_that_cannot_succeed_is_dropped() {
    let (_d, s) = testkit::store();
    let os = Arc::new(MemStore::new());
    let r = remote(&s, &os, Duration::from_millis(5));
    r.push_later(ID);
    wait_for("the missing snapshot's job to end", || r.pushes_pending() == 0);
    let mut m = testkit::commit(&s);
    m.artifacts.mem.tiers.disk = None;
    snapshots::write_manifest(&s, &m).unwrap();
    r.push_later(ID);
    wait_for("the memory-only snapshot's job to end", || {
        r.pushes_pending() == 0
    });
    assert!(os.keys().is_empty());
}

#[test]
fn cancelling_stops_a_retrying_push_at_once() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let os = Arc::new(MemStore::new());
    os.set_outage(true);
    let r = remote(&s, &os, Duration::from_secs(60));
    r.push_later(ID);
    wait_for("the first attempt", || !os.log().is_empty());
    let t = Instant::now();
    r.cancel_push(ID);
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "never waits out the backoff"
    );
    assert_eq!(r.pushes_pending(), 0);
    r.cancel_push(ID);
    r.push_later(ID);
    wait_for("the second job", || os.log().len() >= 2);
    assert_eq!(r.cancel_pushes(), [ID]);
    assert_eq!(r.pushes_pending(), 0);
}

#[test]
fn the_renewer_rewrites_held_leases_and_shutdown_removes_them() {
    let (_d, s) = testkit::store();
    let os = Arc::new(MemStore::new());
    let r = remote(&s, &os, RETRY_MIN);
    let g = r.leases.acquire(ID).unwrap();
    assert_eq!(r.info().leases, 1);
    r.start_renewer_every(Duration::from_millis(10));
    wait_for("two renewals", || {
        os.log().iter().filter(|l| l.method == "PUT").count() >= 3
    });
    let t = Instant::now();
    r.shutdown();
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(os.keys().is_empty(), "leases released");
    drop(g);
    r.shutdown();
}

#[test]
fn operations_without_a_store_say_how_to_configure_one() {
    let e = require(None, "`snapshots push`").unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("--remote-url"), "{e}");
    let (_d, s) = testkit::store();
    let r = remote(&s, &Arc::new(MemStore::new()), RETRY_MIN);
    assert!(require(Some(&r), "x").is_ok());
}

#[test]
fn a_stop_wakes_a_sleeper() {
    let s = Arc::new(Stop::default());
    assert!(!s.sleep(Duration::from_millis(1)));
    let s2 = s.clone();
    let h = std::thread::spawn(move || s2.sleep(Duration::from_secs(60)));
    std::thread::sleep(Duration::from_millis(10));
    s.stop();
    assert!(h.join().unwrap());
    assert!(s.is_stopped());
}
