//! GC safety: compaction, interleaved with everything else that can go wrong,
//! never changes what the replicas converge to. Every run is checked against
//! a reference that never compacts until the end (see `sim::properties`).
//!
//! 6,000 seeds, in shards so that they run in parallel.

use sim::{run, seed_at, Faults, Profile, Stats};

fn sim_gc_safety(shard: u64) {
    let mut total = Stats::default();
    for n in 0..1_500 {
        let seed = seed_at(100 + shard, n);
        let random = Profile::from_seed(seed);
        // Slow, lossy links keep ops in flight while others compact.
        let latency = (1, random.network.latency.1.max(600));
        let network = Faults { latency, ..random.network };
        let outcome = run(seed, &Profile { checkpoints: 25, network, ..random });
        if let Some(v) = outcome.violation {
            panic!("seed {seed:#034x}: {v}");
        }
        total.add(&outcome.stats);
    }
    assert!(total.tombstones_dropped > 10_000, "{total:?}");
}

#[test]
fn sim_gc_safety_0() {
    sim_gc_safety(0);
}

#[test]
fn sim_gc_safety_1() {
    sim_gc_safety(1);
}

#[test]
fn sim_gc_safety_2() {
    sim_gc_safety(2);
}

#[test]
fn sim_gc_safety_3() {
    sim_gc_safety(3);
}

/// Memory follows how often replicas compact, not how long they have run.
///
/// Compactions happen at random times here, so the peak is set by the longest
/// gap between two, and the longest of `n` random gaps grows like `ln n`:
/// about twofold for ten times the run. Without compaction it is tenfold.
#[test]
fn tombstones_plateau() {
    let peak = |length: u64, checkpoints: u64| {
        let calm = Profile::calm();
        let profile = Profile {
            duration: calm.duration * length,
            edits: 300 * length,
            checkpoints: checkpoints * length,
            ..calm
        };
        let outcome = run(seed_at(200, 0), &profile);
        assert_eq!(outcome.violation, None);
        outcome.stats.peak_tombstones
    };
    let (short, long, without_gc) = (peak(1, 30), peak(10, 30), peak(10, 0));
    println!("peak tombstones: {short}, {long} at 10x, {without_gc} at 10x without compaction");
    assert!(long < 4 * short, "{long} vs {short}");
    assert!(without_gc > 5 * long, "{without_gc} vs {long}");
}
