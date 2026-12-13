use super::*;
use crate::remote::mem::MemStore;
use crate::remote::testkit;
use propel_proto::ErrorCode;

const SNAP: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";

fn key(host: &str) -> String {
    lease_key(&testkit::cfg(), SNAP, host)
}

#[test]
fn a_lease_pins_for_its_ttl() {
    let now: Timestamp = "2026-12-12T10:00:00Z".parse().unwrap();
    let b = LeaseBody::new(SNAP, "h_00", now);
    assert_eq!(b.expires_at, "2026-12-12T10:05:00Z".parse().unwrap());
    let raw = serde_json::to_vec(&b).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(v["expires_at"], "2026-12-12T10:05:00Z");
    assert!(LeaseBody::pins(&raw, now));
    assert!(
        LeaseBody::pins(&raw, "2026-12-12T10:09:59Z".parse().unwrap()),
        "a reader whose clock runs up to SKEW ahead still sees it pin"
    );
    assert!(
        !LeaseBody::pins(&raw, "2026-12-12T10:10:00Z".parse().unwrap()),
        "expired SKEW past its expires_at"
    );
    assert!(
        LeaseBody::pins(br#"{"expires_at":"9999-12-31T23:59:59Z"}"#, now),
        "no overflow at the end of time"
    );
    assert!(
        LeaseBody::pins(b"not json", now),
        "unreadable pins: GC never guesses"
    );
    assert!(
        LeaseBody::pins(br#"{"expires_at":"2099-01-01T00:00:00Z"}"#, now),
        "only expires_at is needed"
    );
    assert_eq!((TTL.as_secs(), RENEW.as_secs(), SKEW.as_secs()), (300, 60, 300));
}

#[test]
fn put_and_read_report_each_hosts_lease() {
    let m = MemStore::new();
    let cfg = testkit::cfg();
    let now = Timestamp::now();
    put(&cfg, &m, SNAP, "h_00", now).unwrap();
    m.insert(&key("h_01"), br#"{"expires_at":"2000-01-01T00:00:00Z"}"#, now);
    let mut got = read(&cfg, &m, SNAP, now).unwrap();
    got.sort();
    assert_eq!(got, [("h_00".to_owned(), true), ("h_01".to_owned(), false)]);
    assert!(
        read(&cfg, &m, "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X", now)
            .unwrap()
            .is_empty()
    );
    m.set_outage(true);
    assert!(read(&cfg, &m, SNAP, now).is_err());
}

#[test]
fn leases_are_refcounted_written_once_renewed_and_deleted_by_the_last_holder() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    assert_eq!(l.host(), "h_00");
    let a = l.acquire(SNAP).unwrap();
    let b = l.acquire(SNAP).unwrap();
    assert_eq!(a.snapshot(), SNAP);
    assert_eq!(
        m.log().iter().filter(|x| x.method == "PUT").count(),
        1,
        "written once"
    );
    assert!(m.object(&key("h_00")).is_some());
    assert_eq!(l.held(), [SNAP]);
    assert_eq!(l.renew(), 1);
    assert_eq!(m.log().iter().filter(|x| x.method == "PUT").count(), 2);
    drop(a);
    assert!(m.object(&key("h_00")).is_some(), "still held");
    drop(b);
    assert!(m.object(&key("h_00")).is_none(), "the last holder deletes it");
    assert!(l.held().is_empty());
    assert!(format!("{l:?}").contains("h_00"));
}

#[test]
fn a_lease_that_cant_be_written_refuses_the_holder() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    m.refuse_puts(Some(403));
    let e = l.acquire(SNAP).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteStoreFailed);
    assert!(e.to_string().contains("leasing"), "{e}");
    assert!(l.held().is_empty());
}

#[test]
fn renewal_and_release_failures_are_logged_not_fatal() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    let g = l.acquire(SNAP).unwrap();
    m.set_outage(true);
    assert_eq!(l.renew(), 0);
    drop(g);
    assert!(l.held().is_empty(), "released here; the object lapses on its own");
    m.set_outage(false);
    assert!(m.object(&key("h_00")).is_some());
}

#[test]
fn release_all_deletes_every_held_lease() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    let g = l.acquire(SNAP).unwrap();
    let h = l.acquire("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X").unwrap();
    l.release_all();
    assert!(m.keys().is_empty());
    drop((g, h));
    assert!(
        m.keys().is_empty(),
        "a guard dropped after release_all is a no-op"
    );
}

/// A release's DELETE and a concurrent first acquire's PUT are ordered by the lock: whichever
/// way they interleave, a held lease is in the store.
#[test]
fn a_release_racing_an_acquire_never_deletes_the_new_lease() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    for _ in 0..200 {
        let a = l.acquire(SNAP).unwrap();
        let l2 = l.clone();
        let t = std::thread::spawn(move || l2.acquire(SNAP).unwrap());
        drop(a);
        let b = t.join().unwrap();
        assert_eq!(l.held(), [SNAP]);
        assert!(m.get(&key("h_00")).is_ok(), "the held lease is in the store");
        drop(b);
        assert!(l.held().is_empty());
        assert!(m.get(&key("h_00")).is_err());
    }
}

/// A [`MemStore`] whose lease PUTs take a while, so a release can land in the middle of one.
#[derive(Debug)]
struct SlowPuts {
    inner: Arc<MemStore>,
    putting: std::sync::mpsc::SyncSender<()>,
}

impl crate::remote::RangeGet for SlowPuts {
    fn get_range(
        &self,
        key: &str,
        off: u64,
        len: u64,
    ) -> std::result::Result<Vec<u8>, crate::remote::StoreError> {
        self.inner.get_range(key, off, len)
    }
}

impl ObjectStore for SlowPuts {
    fn get(&self, key: &str) -> std::result::Result<Vec<u8>, crate::remote::StoreError> {
        self.inner.get(key)
    }
    fn get_to(
        &self,
        key: &str,
        dst: &mut dyn std::io::Write,
    ) -> std::result::Result<u64, crate::remote::StoreError> {
        self.inner.get_to(key, dst)
    }
    fn put(
        &self,
        key: &str,
        body: &mut dyn std::io::Read,
        len: u64,
        sha256: &crate::digest::Sha256Hex,
    ) -> std::result::Result<(), crate::remote::StoreError> {
        let _ = self.putting.try_send(());
        std::thread::sleep(std::time::Duration::from_millis(150));
        self.inner.put(key, body, len, sha256)
    }
    fn head(&self, key: &str) -> std::result::Result<Option<u64>, crate::remote::StoreError> {
        self.inner.head(key)
    }
    fn delete(&self, key: &str) -> std::result::Result<(), crate::remote::StoreError> {
        self.inner.delete(key)
    }
    fn list(
        &self,
        prefix: &str,
    ) -> std::result::Result<Vec<crate::remote::ObjectInfo>, crate::remote::StoreError> {
        self.inner.list(prefix)
    }
}

#[test]
fn a_release_during_a_renewal_leaves_no_lease_behind() {
    let inner = Arc::new(MemStore::new());
    let (tx, rx) = std::sync::mpsc::sync_channel(8);
    let slow = SlowPuts {
        inner: inner.clone(),
        putting: tx,
    };
    let l = Arc::new(Leases::new(testkit::cfg(), Arc::new(slow), "h_00".into()));
    let g = l.acquire(SNAP).unwrap();
    rx.recv().unwrap();
    let renewer = {
        let l = l.clone();
        std::thread::spawn(move || l.renew())
    };
    // The renewal's PUT is in flight: the release waits for it, then deletes.
    rx.recv().unwrap();
    drop(g);
    assert_eq!(renewer.join().unwrap(), 1);
    assert_eq!(inner.head(&key("h_00")).unwrap(), None, "no lease nobody holds");
    assert!(l.held().is_empty());
    // Released before the renewal: nothing to rewrite.
    assert_eq!(l.renew(), 0);
    assert_eq!(inner.head(&key("h_00")).unwrap(), None);
}
