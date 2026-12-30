//! Bugs the simulator found, reduced to the shortest schedule that shows
//! them. The seed named in each is the one that found it.

use log_store::{Dir, Store};
use merge_core::ReplicaId;
use sim::SimDisk;

const A: ReplicaId = ReplicaId(1);

fn open(disk: &SimDisk) -> Store<SimDisk> {
    Store::open(disk.clone(), A, [A]).unwrap()
}

fn text(store: &Store<SimDisk>) -> String {
    store.replica().doc().visible().into_iter().map(|(_, c)| c).collect()
}

/// Seed 0xbbe50b18a9e5d8f49a49db43812409c3. The process dies after writing a
/// record but before flushing it. The restarted process reads it from the OS
/// cache and builds on it; then the power goes.
#[test]
fn recovery_makes_durable_whatever_it_accepts() {
    let disk = SimDisk::new();
    let mut store = open(&disk);
    store.insert(None, 'a').unwrap();
    disk.kill_after(3); // body, flush, length, then dies on the flush
    assert!(store.insert(None, 'b').is_err());
    disk.restart_process();

    let store = open(&disk);
    assert_eq!(text(&store), "ba");
    disk.lose_power(|_| 0);
    assert_eq!(text(&open(&disk)), "ba");
}

/// As above, for a snapshot: the manifest is written, not flushed, and
/// accepted. The checkpoint after that relies on it as the fallback.
#[test]
fn recovery_makes_an_accepted_snapshot_durable() {
    for died_after in 0..12 {
        let disk = SimDisk::new();
        let mut store = open(&disk);
        store.insert(None, 'a').unwrap();
        disk.kill_after(died_after);
        let _ = store.checkpoint();
        disk.restart_process();

        let mut store = open(&disk);
        store.insert(None, 'b').unwrap();
        store.checkpoint().unwrap();
        disk.lose_power(|_| 0);
        disk.damage_newest_snapshot();
        assert_eq!(text(&open(&disk)), "ba", "died after {died_after}");
    }
}

/// Seed 0xffca1e5017f5217e9dfdcf12ffb1e77f. An append runs out of space, and
/// the segment is then closed. The half-written record must not come back
/// from the dead inside a closed segment.
#[test]
fn a_failed_append_leaves_nothing_in_a_closed_segment() {
    let disk = SimDisk::new();
    let mut store = open(&disk);
    store.insert(None, 'a').unwrap();
    disk.fill_after(30);
    assert!(store.insert(None, 'b').is_err());
    disk.free_space();
    store.checkpoint().unwrap();
    // Of the segment's unflushed changes, if there are any, the partial write
    // lands and the truncation after it does not.
    let mut fates = [2, 0].into_iter();
    disk.lose_power(|n| if n == 3 { fates.next().unwrap_or(0) } else { n - 1 });
    disk.damage_newest_snapshot();
    assert_eq!(text(&open(&disk)), "a");
    assert!(disk.list().unwrap().len() > 1);
}

/// The flush that commits a record fails, and the process restarts. The
/// record is readable, but flushing again will not write it.
#[test]
fn recovery_does_not_trust_a_flush_that_failed_before() {
    for failing in [1, 2] {
        let disk = SimDisk::new();
        let mut store = open(&disk);
        store.insert(None, 'a').unwrap();
        disk.fail_sync_after(failing - 1);
        assert!(store.insert(None, 'b').is_err());
        assert!(store.must_reopen());
        assert!(store.insert(None, 'c').is_err());
        disk.restart_process();

        let accepted = text(&open(&disk));
        disk.lose_power(|_| 0);
        assert_eq!(text(&open(&disk)), accepted, "flush {failing}");
    }
}

/// As above, for a snapshot: its flush fails, and the process dies before it
/// can clean up. The next one finds a snapshot that looks fine.
#[test]
fn recovery_does_not_trust_a_snapshot_whose_flush_failed() {
    for failing in 0..2 {
        for died_after in 0..12 {
            let disk = SimDisk::new();
            let mut store = open(&disk);
            store.insert(None, 'a').unwrap();
            disk.fail_sync_after(failing);
            disk.kill_after(died_after);
            let _ = store.checkpoint();
            disk.restart_process();
            disk.sync_works_again();

            let mut store = open(&disk);
            store.insert(None, 'b').unwrap();
            store.checkpoint().unwrap();
            disk.lose_power(|_| 0);
            disk.damage_newest_snapshot();
            let what = format!("flush {failing} failed, died after {died_after}");
            let store = Store::open(disk, A, [A]).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(text(&store), "ba", "{what}");
        }
    }
}
