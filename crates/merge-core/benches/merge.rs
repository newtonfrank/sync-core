//! `make bench-merge`: how long merging one remote op takes.
//!
//! Three authors type, delete and set attributes at the same time, 10,000 ops
//! in all. A fourth replica takes the ops in, out of order within a window,
//! as from a network. Every op is timed on its own, from arrival to
//! integrated, because the promise is about the slowest ones; criterion, which
//! only reports averages, then tracks the whole history for regressions.

// A benchmark has to read the clock; the crate it measures must not.
#![allow(clippy::disallowed_types)]

use std::time::{Duration, Instant};

use bench::{Gate, Measurement};
use criterion::Criterion;
use merge_core::{Envelope, Replica, ReplicaId};

const OPS: usize = 10_000;
const ROUNDS: usize = 50;

fn history() -> Vec<Envelope> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut random = move |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 11) % below as u64) as usize
    };
    let mut authors: Vec<Replica> = (1..=3).map(|n| Replica::new(ReplicaId(n), [])).collect();
    let mut ops: Vec<Envelope> = Vec::with_capacity(OPS);
    let mut cursors = [None; 3];
    while ops.len() < OPS {
        // Take turns in bursts, unseen by the others until each burst ends.
        let start = ops.len();
        for (author, cursor) in authors.iter_mut().zip(&mut cursors) {
            let visible = author.doc().visible();
            if random(4) == 0 || cursor.is_some_and(|tag| !author.doc().is_live(tag)) {
                *cursor = visible.get(random(visible.len() + 1)).map(|(tag, _)| *tag);
            }
            for _ in 0..1 + random(20) {
                let env = match (*cursor, random(10)) {
                    (Some(tag), 0) => author.mint_set(tag, "bold".into(), "true".into()),
                    (Some(tag), 1) => author.mint_delete(tag),
                    (after, _) => author.mint_insert(after, 'x'),
                }
                .unwrap();
                match env.op {
                    merge_core::Op::Ins { tag, .. } => *cursor = Some(tag),
                    merge_core::Op::Del { .. } => *cursor = None,
                    merge_core::Op::SetReg { .. } => {}
                }
                author.integrate(env.clone());
                ops.push(env);
            }
        }
        for author in &mut authors {
            for env in &ops[start..] {
                author.offer(env.clone());
            }
            while let Some(env) = author.next_ready() {
                author.integrate(env);
            }
        }
    }
    ops.truncate(OPS);
    for i in 0..ops.len() {
        let j = (i + random(32)).min(ops.len() - 1);
        ops.swap(i, j);
    }
    ops
}

/// Merges `ops` into a fresh replica, reporting the time each took.
fn merge(ops: &[Envelope], mut timed: impl FnMut(Duration)) -> Replica {
    let mut replica = Replica::new(ReplicaId(9), []);
    for env in ops {
        let env = env.clone();
        let start = Instant::now();
        replica.offer(env);
        while let Some(ready) = replica.next_ready() {
            replica.integrate(ready);
        }
        timed(start.elapsed());
    }
    replica
}

fn main() {
    let ops = history();
    let mut times = Vec::with_capacity(OPS * ROUNDS);
    for _ in 0..ROUNDS {
        let replica = merge(&ops, |time| times.push(time));
        assert_eq!(replica.seen().values().sum::<u64>() as usize, OPS, "all ops integrated");
    }
    times.sort_unstable();
    let at = |permille: usize| times[times.len() * permille / 1000].as_secs_f64() * 1e3;
    let harness = format!(
        "{OPS} ops by 3 concurrent authors, each op timed, {ROUNDS} rounds; median {:.2} µs, 99.9% {:.1} µs; in memory, no disk",
        at(500) * 1e3,
        at(999) * 1e3
    );
    Measurement::new("merge_p99", at(990), "ms", Gate::Below, 2.0, harness).record();

    let mut criterion = Criterion::default().configure_from_args().sample_size(20);
    criterion.bench_function("merge 10,000 ops", |b| b.iter(|| merge(&ops, |_| {})));
    criterion.final_summary();
}
