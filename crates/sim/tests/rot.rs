//! Bit-rot anywhere on disk. A store may refuse to open, or open with
//! everything it had. What it may never do is open with less, or different.

use log_store::{OpenError, Store};
use merge_core::ReplicaId;
use sim::SimDisk;

const A: ReplicaId = ReplicaId(1);

/// A small deterministic generator, enough to vary the cases.
fn generator(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    move |below| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) % below
    }
}

/// A store with a history of edits and checkpoints, closed cleanly.
fn write_history(disk: &SimDisk, random: &mut impl FnMut(u64) -> u64) -> Vec<u8> {
    let mut store = Store::open(disk.clone(), A, [A]).unwrap().with_segment_cap(400);
    for _ in 0..10 + random(60) {
        let visible = store.replica().doc().visible();
        let target = visible.get(random(visible.len() as u64 + 1) as usize).map(|(t, _)| *t);
        match (target, random(10)) {
            (Some(t), 0..=2) => drop(store.delete(t).unwrap()),
            (Some(t), 3) => drop(store.set(t, "k".into(), "v".repeat(1 + random(300) as usize)).unwrap()),
            (after, _) => drop(store.insert(after, 'x').unwrap()),
        }
        if random(12) == 0 {
            store.checkpoint().unwrap();
        }
    }
    content(&store)
}

/// Everything there is, at a common compaction level.
fn content(store: &Store<SimDisk>) -> Vec<u8> {
    let mut doc = store.replica().doc().clone();
    doc.compact(doc.frontier());
    [doc.snapshot_bytes(), format!("{:?}", store.replica().seen()).into_bytes()].concat()
}

fn rot(extension: &str) {
    let (mut refused, mut intact) = (0, 0);
    for seed in 0..3_000 {
        let mut random = generator(seed);
        let disk = SimDisk::new();
        let before = write_history(&disk, &mut random);
        let Some((name, at, old)) = disk.flip_a_bit(|name| name.ends_with(extension), &mut random)
        else {
            continue;
        };
        match Store::open(disk, A, [A]) {
            Ok(store) if content(&store) == before => intact += 1,
            Err(OpenError::Corrupt { .. }) => refused += 1,
            Ok(_) => panic!("seed {seed}: silently lost data to a flip of {old:#04x} at {name}:{at}"),
            Err(e) => panic!("seed {seed}: {e}"),
        }
    }
    println!("{extension}: {refused} refused, {intact} unaffected");
    assert!(refused + intact > 1_000);
}

#[test]
fn log_rot_is_never_silent() {
    rot(".seg");
}

#[test]
fn snapshot_rot_is_never_silent() {
    rot(".snap");
}

#[test]
fn manifest_rot_is_never_silent() {
    rot(".manifest");
}
