use super::*;

const GIB: u64 = 1 << 30;

/// The chaos run is split into this many tests so libtest runs them in parallel: as one test, its
/// 64 seeds took ~95 s of a ~105 s `cargo test` on one core while the others idled.
const SHARDS: u64 = 16;
/// Seeds per shard: 64 in all.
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
    // The run did something either way: work was done and refused.
    assert!(totals[0] > 0, "{totals:?}");
    if std::env::var_os("PROPEL_CHAOS_SEED").is_none() {
        assert!(totals[1] > 0, "nothing was ever refused: {totals:?}");
    }
    crate::logln!(
        "chaos shard {shard}: {} done, {} refused, {} skipped",
        totals[0],
        totals[1],
        totals[2]
    );
}

macro_rules! chaos_shards {
    ($($name:ident = $shard:literal),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                chaos_shard($shard);
            }
        )*
        #[test]
        fn the_shards_cover_every_seed_once() {
            let shards = [$($shard),*];
            assert_eq!(shards, std::array::from_fn::<u64, { SHARDS as usize }, _>(|i| i as u64));
        }
    };
}

chaos_shards! {
    chaos_keeps_every_capacity_invariant_00 = 0,
    chaos_keeps_every_capacity_invariant_01 = 1,
    chaos_keeps_every_capacity_invariant_02 = 2,
    chaos_keeps_every_capacity_invariant_03 = 3,
    chaos_keeps_every_capacity_invariant_04 = 4,
    chaos_keeps_every_capacity_invariant_05 = 5,
    chaos_keeps_every_capacity_invariant_06 = 6,
    chaos_keeps_every_capacity_invariant_07 = 7,
    chaos_keeps_every_capacity_invariant_08 = 8,
    chaos_keeps_every_capacity_invariant_09 = 9,
    chaos_keeps_every_capacity_invariant_10 = 10,
    chaos_keeps_every_capacity_invariant_11 = 11,
    chaos_keeps_every_capacity_invariant_12 = 12,
    chaos_keeps_every_capacity_invariant_13 = 13,
    chaos_keeps_every_capacity_invariant_14 = 14,
    chaos_keeps_every_capacity_invariant_15 = 15,
}

/// A 6 GiB VM (what `propel setup` gives a Mac at least) after three builds of a 2 GiB server:
/// the hot tiers of the older two are evicted as each build needs room, and one instance still
/// starts with its hugepages — Propel's own cache never refuses it.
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
