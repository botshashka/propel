use super::*;

const GIB: u64 = 1 << 30;

/// Seeds per chaos shard (64 in all): the run is split into tests so libtest runs it in
/// parallel; as one test it was most of `cargo test`'s wall time.
const SEEDS_PER_SHARD: u64 = 4;

/// The seeds and steps shard `shard` runs: `PROPEL_CHAOS_SEED` (one seed, in shard 0 alone) and
/// `PROPEL_CHAOS_STEPS`, else its 4 of seeds 0..64 × 200 steps.
fn plan(shard: u64) -> (Vec<u64>, usize) {
    let steps = std::env::var("PROPEL_CHAOS_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let seeds = match std::env::var("PROPEL_CHAOS_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        Some(one) if shard == 0 => vec![one],
        Some(_) => vec![],
        None => (shard * SEEDS_PER_SHARD..(shard + 1) * SEEDS_PER_SHARD).collect(),
    };
    (seeds, steps)
}

/// A host for `seed`: mostly tight (a 6 or 8 GiB VM), sometimes roomy; either backing.
fn host_for(seed: u64) -> (Model, Rng) {
    let mut rng = Rng::new(seed);
    let ram = [6 * GIB, 6 * GIB, 8 * GIB, 16 * GIB][rng.below(4) as usize];
    let os = (300 + rng.below(600)) * MIB;
    let baseline = if rng.chance(25) { rng.below(64) } else { 0 };
    let backing = if rng.chance(60) {
        MemoryBacking::Hugetlb2m
    } else {
        MemoryBacking::Uffd4k
    };
    let mem = if rng.chance(75) { 2 * GIB } else { GIB };
    (Model::new(ram, os, baseline, backing, mem), rng)
}

fn chaos_shard(shard: u64) {
    let (seeds, steps) = plan(shard);
    if seeds.is_empty() {
        return;
    }
    let mut totals = [0usize; 3];
    for seed in seeds {
        let (mut m, mut rng) = host_for(seed);
        m.log.push(format!(
            "seed {seed}: {} MiB RAM, {} MiB OS, baseline {} pages, {:?}, {} MiB guests",
            m.host.ram / MIB,
            m.host.os / MIB,
            m.host.baseline,
            m.backing,
            m.mem / MIB
        ));
        m.check("start");
        for _ in 0..steps {
            match m.step(&mut rng) {
                Outcome::Done => totals[0] += 1,
                Outcome::Refused(_) => totals[1] += 1,
                Outcome::Skipped => totals[2] += 1,
            }
        }
        m.teardown();
    }
    // The default run did something: work was done and refused. A chosen seed or step count is
    // a debugging run, which may do neither.
    if std::env::var_os("PROPEL_CHAOS_SEED").is_none() && std::env::var_os("PROPEL_CHAOS_STEPS").is_none() {
        assert!(
            totals[0] > 0 && totals[1] > 0,
            "nothing done or nothing refused: {totals:?}"
        );
    }
    crate::logln!(
        "chaos shard {shard}: {} done, {} refused, {} skipped",
        totals[0],
        totals[1],
        totals[2]
    );
}

/// One test per name, numbered from `$n`: `chaos_keeps_every_capacity_invariant::s00` and on.
macro_rules! chaos_shards {
    ($n:expr;) => {};
    ($n:expr; $name:ident $($rest:ident)*) => {
        #[test]
        fn $name() {
            super::chaos_shard($n);
        }
        chaos_shards!($n + 1; $($rest)*);
    };
}

mod chaos_keeps_every_capacity_invariant {
    chaos_shards!(0; s00 s01 s02 s03 s04 s05 s06 s07 s08 s09 s10 s11 s12 s13 s14 s15);
}

/// A 6 GiB VM (what `propel-engine setup` gives a Mac at least) after three builds of a 2 GiB
/// server: the hot tiers of the older two are evicted as each build needs room, and one instance
/// still starts with its hugepages — Propel's own cache never refuses it.
#[test]
fn lone_instance_fits_6g_with_3_snapshots() {
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    assert!(m.host.available() >= 5600 * MIB);
    let ids: Vec<String> = (0..3).map(|_| m.build(true).unwrap()).collect();
    m.check("three builds");
    let hot: Vec<bool> = ids
        .iter()
        .map(|id| Model::hot_ready(&crate::snapshots::load(&m.store, id).unwrap()))
        .collect();
    assert_eq!(hot, [false, false, true], "the older hot tiers made room");
    m.spawn(&ids[2]).unwrap();
    m.check("the spawn");
    assert_eq!(m.instances(), 1);
    // A second one doesn't fit, and says so in pages.
    let e = m.spawn(&ids[2]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);
    assert!(e.to_string().contains("2 MiB hugepages"), "{e}");
    assert_eq!(m.instances(), 1);
    // An older snapshot re-warms from disk only by evicting the idle one — never the live one:
    // there's no room, so it is refused and the live tier stays.
    let e = m.spawn(&ids[0]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}");
    m.check("refused re-warm");
    m.teardown();
}

#[test]
fn the_simulated_kernel_grants_what_ram_and_fragmentation_allow() {
    let m = Model::new(4 * GIB, 0, 10, MemoryBacking::Hugetlb2m, GIB);
    let h = &m.host;
    assert_eq!(
        (h.pool(), h.free_pages(), h.available()),
        (10, 10, 4 * GIB - 20 * MIB)
    );
    h.frag.set(5);
    h.set_total(100).unwrap();
    assert_eq!(h.pool(), 15, "fragmentation caps a grow");
    h.frag.set(u64::MAX);
    h.set_total(10_000).unwrap();
    assert_eq!(h.pool(), 2048, "RAM caps it");
    assert_eq!(h.available(), 0);
    // A hot file holds pages; a shrink frees only free ones.
    std::fs::write(m.store.hugetlb_hot("x"), vec![0; 3 * 2 * MIB as usize]).unwrap();
    assert_eq!(h.hot_pages(), 3);
    h.set_total(0).unwrap();
    assert_eq!(h.pool(), 3);
    assert_eq!(
        (h.total().unwrap(), h.usable().unwrap(), h.mem_available()),
        (3, 0, Some(4 * GIB - 6 * MIB))
    );
    std::fs::write(m.store.shm_hot("y"), vec![0; MIB as usize]).unwrap();
    assert_eq!(h.tmpfs_hot_bytes(), MIB);
    assert!(!h.fixed());
}

#[test]
fn the_rng_is_seeded_and_spread() {
    let a: Vec<u64> = {
        let mut r = Rng::new(7);
        (0..4).map(|_| r.next_u64()).collect()
    };
    let b: Vec<u64> = {
        let mut r = Rng::new(7);
        (0..4).map(|_| r.next_u64()).collect()
    };
    assert_eq!(a, b);
    let mut r = Rng::new(1);
    let mut seen = [false; 10];
    for _ in 0..1000 {
        seen[r.below(10) as usize] = true;
    }
    assert!(seen.iter().all(|&s| s));
    assert!((0..1000).filter(|_| r.chance(30)).count().abs_diff(300) < 80);
}

#[test]
fn a_refused_build_or_hibernate_holds_nothing() {
    // 3 GiB of RAM: a 2 GiB build needs 4 GiB plus headroom.
    let mut m = Model::new(3 * GIB, 0, 0, MemoryBacking::Uffd4k, 2 * GIB);
    let e = m.build(true).unwrap_err();
    assert!(e.to_string().starts_with("capacity exhausted: build RAM"), "{e}");
    m.check("refused build");
    let mut m = Model::new(16 * GIB, 0, 0, MemoryBacking::Uffd4k, 2 * GIB);
    let id = m.build(true).unwrap();
    m.spawn(&id).unwrap();
    m.hibernate(0).unwrap();
    assert_eq!(m.instances(), 0);
    m.check("hibernated");
    m.teardown();
}

/// After a reboot, `serve`'s pre-warm re-warms the newest disk-backed snapshot when its hot tier
/// and one instance fit; on a host where they don't, it does nothing (never evicts, never fails),
/// and a spawn still works as before.
#[test]
fn a_prewarm_after_a_reboot_takes_only_free_room() {
    let mut m = Model::new(16 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    let old = m.build(true).unwrap();
    let new = m.build(true).unwrap();
    m.reboot();
    assert!(m.prewarm());
    m.check("pre-warmed");
    let hot = |m: &Model, id: &str| Model::hot_ready(&crate::snapshots::load(&m.store, id).unwrap());
    assert!(hot(&m, &new) && !hot(&m, &old), "the newest one is warmed");
    m.spawn(&new).unwrap();
    m.teardown();

    // 6 GiB, a live instance of one snapshot: the other's re-warm would need an eviction.
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    let a = m.build(true).unwrap();
    m.reboot();
    let b = m.build(true).unwrap();
    m.spawn(&b).unwrap();
    assert!(!m.prewarm(), "no room without evicting");
    assert!(hot(&m, &b) && !hot(&m, &a));
    m.check("no pre-warm");
    m.teardown();
}

/// Two spawns of two hot snapshots queued together on a 6 GiB VM with room for one instance:
/// the head is admitted at once, evicting the tier of the request queued behind it (which holds
/// nothing); the second waits, and is admitted, its tier re-warmed, once the first is killed.
#[test]
fn two_queued_spawns_never_wait_on_each_other() {
    for backing in [MemoryBacking::Hugetlb2m, MemoryBacking::Uffd4k] {
        let mut m = Model::new(6 * GIB, 410 * MIB, 0, backing, 2 * GIB);
        let a = m.build(true).unwrap();
        let b = m.build(true).unwrap();
        let hot = |m: &Model, id: &str| Model::hot_ready(&crate::snapshots::load(&m.store, id).unwrap());
        // The second build evicted the first's tier; both are cached again (as after two
        // earlier runs on a roomier moment), which fits beside no instance.
        assert!(!hot(&m, &a));
        m.admit_hot(&[]).unwrap();
        m.rewarm(&mut crate::snapshots::load(&m.store, &a).unwrap());
        m.check("both tiers hot");
        m.enqueue(&a).unwrap();
        m.enqueue(&b).unwrap();
        assert!(
            hot(&m, &a) && hot(&m, &b),
            "{backing:?}: both planned, both tiers hot"
        );
        assert_eq!(m.queued(), 2);
        m.admit_head().unwrap();
        m.check("the head admitted");
        assert_eq!((m.instances(), m.queued()), (1, 1));
        assert!(!hot(&m, &b), "{backing:?}: the queued request's tier made room");
        let e = m.admit_head().unwrap_err();
        assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}");
        assert_eq!(m.queued(), 1, "the refused head stays the head");
        m.kill(0);
        m.admit_head().unwrap();
        m.check("the second admitted");
        assert!(
            hot(&m, &b) && m.queued() == 0,
            "{backing:?}: re-warmed once admitted"
        );
        m.teardown();
    }
}

/// Builds queue too (`wait_capacity_ms`), holding nothing: three of a 2 GiB server started
/// together on a 6 GiB VM each get their turns (bake VM, snapshot VM), the older hot tiers making
/// room; a build queued
/// behind a spawn of a cached snapshot is admitted after it, and once that instance is killed a
/// build blocked at the head goes on, evicting the queued spawn's idle tier if it must.
#[test]
fn queued_builds_take_their_turn_with_spawns() {
    for backing in [MemoryBacking::Hugetlb2m, MemoryBacking::Uffd4k] {
        let mut m = Model::new(6 * GIB, 410 * MIB, 0, backing, 2 * GIB);
        for _ in 0..3 {
            m.enqueue_build(true, true);
        }
        // Three bakes, then (each queued anew at the back) three snapshot VMs.
        for i in 0..6 {
            m.admit_head().unwrap();
            m.check(&format!("build admission {i}"));
        }
        assert_eq!((m.queued(), m.snapshots().len()), (0, 3), "{backing:?}");
        let newest = m.snapshots().into_iter().max_by_key(|s| s.created_at).unwrap().id;
        m.enqueue(&newest).unwrap();
        m.enqueue_build(true, false);
        m.enqueue(&newest).unwrap();
        m.admit_head().unwrap();
        assert_eq!((m.instances(), m.queued()), (1, 2));
        // Beside a live 2 GiB instance, a build's two VMs don't fit: it stays the head.
        let e = m.admit_head().unwrap_err();
        assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}");
        assert!(
            e.to_string().starts_with("capacity exhausted: build RAM ("),
            "{e}"
        );
        assert_eq!(m.queued(), 2);
        m.kill(0);
        m.admit_head().unwrap();
        m.check("the queued build");
        assert_eq!((m.snapshots().len(), m.queued()), (4, 1), "{backing:?}");
        m.admit_head().unwrap();
        m.check("the spawn behind it");
        assert_eq!((m.instances(), m.queued()), (1, 0));
        m.teardown();
    }
}
