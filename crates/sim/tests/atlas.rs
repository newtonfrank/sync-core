//! The failure atlas (README §5), one test per row the simulator covers. Each
//! isolates its fault, checks every property still holds, and checks that the
//! fault really happened.

use sim::{run, seed_at, Bug, Faults, Outcome, Profile, Stats, Violation};

const SEEDS: u64 = 150;

fn outcomes(base: u64, profile: Profile) -> impl Iterator<Item = Outcome> {
    (0..SEEDS).map(move |n| run(seed_at(base, n), &profile))
}

/// Runs the profile over many seeds; every one must pass.
#[track_caller]
fn all_pass(base: u64, profile: Profile) -> Stats {
    let mut total = Stats::default();
    for o in outcomes(base, profile) {
        if let Some(v) = o.violation {
            panic!("seed {:#034x}: {v}", o.seed);
        }
        total.add(&o.stats);
    }
    total
}

fn with_network(network: Faults) -> Profile {
    Profile { network, ..Profile::calm() }
}

#[test]
fn clean_seed_passes() {
    let stats = all_pass(1, Profile::calm());
    assert_eq!(stats.edits, 60 * SEEDS);
}

#[test]
fn sim_kill_midwrite() {
    let stats = all_pass(2, Profile { kills: 6, ..Profile::calm() });
    assert!(stats.crashes_mid_write > SEEDS, "{stats:?}");
}

/// `kill_midwrite_then_recover_is_consistent`: as above, with snapshots and
/// segment turnover in the way.
#[test]
fn kill_midwrite_then_recover_is_consistent() {
    let stats = all_pass(3, Profile { kills: 6, checkpoints: 12, ..Profile::calm() });
    assert!(stats.crashes_mid_write > SEEDS, "{stats:?}");
}

#[test]
fn sim_partition_delreinsert() {
    let stats = all_pass(4, Profile { partitions: 6, ..Profile::calm() });
    assert!(stats.partitions == 6 * SEEDS && stats.edits > 0);
}

#[test]
fn sim_dup_delivery() {
    let stats =
        all_pass(5, with_network(Faults { latency: (1, 20), drop_permille: 0, dup_permille: 900 }));
    assert!(stats.duplicates > 50 * SEEDS, "{stats:?}");
}

#[test]
fn sim_drop() {
    let stats =
        all_pass(6, with_network(Faults { latency: (1, 20), drop_permille: 700, dup_permille: 0 }));
    assert!(stats.dropped > 50 * SEEDS, "{stats:?}");
}

#[test]
fn sim_reorder() {
    let stats =
        all_pass(7, with_network(Faults { latency: (1, 3000), drop_permille: 0, dup_permille: 0 }));
    assert!(stats.out_of_order > 10 * SEEDS, "{stats:?}");
}

/// Every message takes longer than several heartbeats.
#[test]
fn sim_slow_relay() {
    all_pass(
        8,
        with_network(Faults { latency: (4000, 9000), drop_permille: 0, dup_permille: 0 }),
    );
}

#[test]
fn sim_enospc() {
    let stats = all_pass(9, Profile { full_disks: 4, checkpoints: 6, ..Profile::calm() });
    assert!(stats.refused_edits > SEEDS / 2, "{stats:?}");
}

#[test]
fn sim_failed_fsync() {
    let stats = all_pass(14, Profile { sync_failures: 5, checkpoints: 6, ..Profile::calm() });
    assert!(stats.reopened_after_sync_failure > SEEDS, "{stats:?}");
}

#[test]
fn sim_torn_snapshot() {
    let stats =
        all_pass(10, Profile { kills: 4, checkpoints: 12, snapshot_rot: true, ..Profile::calm() });
    assert!(stats.damaged_snapshots > SEEDS, "{stats:?}");
}

#[test]
fn sim_lamport_bomb() {
    let stats = all_pass(11, Profile { lamport_bombs: 5, ..Profile::calm() });
    assert_eq!(stats.quarantined, 5 * SEEDS);
}

/// `clock_skew_changes_nothing`. Replicas' wall clocks are off by years, and
/// the run is identical to the last byte, because nothing can read one: no
/// API takes a wall-clock time, and `clippy.toml` bans `std::time` from the
/// merge path.
#[test]
fn sim_clock_skew() {
    let skewed = Profile { clock_skew: vec![1 << 40, -(1 << 40), 7], ..Profile::from_seed(12) };
    let straight = Profile { clock_skew: vec![], ..skewed.clone() };
    for n in 0..SEEDS {
        assert_eq!(run(seed_at(12, n), &skewed), run(seed_at(12, n), &straight));
    }
}

/// The point of the exercise: with a real bug present, the harness finds it,
/// and the seed it reports reproduces it exactly, down to the final bytes.
#[track_caller]
fn known_bad_seed_reproduces_identically(bug: Bug, characteristic: fn(&Violation) -> bool) {
    let play = |seed, bug| run(seed, &Profile { bug, ..Profile::from_seed(seed) });
    let found = (0..200)
        .map(|n| play(seed_at(13, n), Some(bug)))
        .find(|o| o.violation.as_ref().is_some_and(characteristic))
        .unwrap_or_else(|| panic!("{bug:?} went unnoticed"));

    assert_eq!(play(found.seed, Some(bug)), found, "{bug:?} did not replay identically");
    // And it is the bug, not the seed.
    assert_eq!(play(found.seed, None).violation, None);
}

#[test]
fn known_bad_seed_lying_disk() {
    known_bad_seed_reproduces_identically(Bug::LyingDisk, |v| {
        matches!(v, Violation::Recovery { .. })
    });
}

#[test]
fn known_bad_seed_eager_gc() {
    known_bad_seed_reproduces_identically(Bug::EagerGc, |v| {
        matches!(v, Violation::Diverged { .. })
    });
}

#[test]
fn known_bad_seed_no_resend() {
    known_bad_seed_reproduces_identically(Bug::NoResend, |v| {
        matches!(v, Violation::NotDelivered { .. })
    });
}
