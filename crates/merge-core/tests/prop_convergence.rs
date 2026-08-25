//! Task 1.5 — the convergence property that gates Milestone 1.
//!
//! `prop_any_partition_converges`: proptest generates a random op DAG across
//! 2-5 replicas. Each replica mints its own local chain of inserts/deletes/
//! register-writes while fully partitioned from every other (referencing
//! only the one shared root, broadcast up front, and its own prior inserts
//! -- never a tag it hasn't itself created or received, matching what
//! `Rga::insert_after`'s contract actually requires). The partition then
//! heals in one boundary: every op from every replica is exchanged with
//! every other replica, each in an independently seeded shuffled order (so
//! this also subsumes `rga.rs`'s `interleave_order_independence` idea, but
//! generated rather than fixed, and across N replicas rather than 2).
//!
//! Property: after the exchange, `converge()` must hold across all
//! replicas -- byte-identical `DocState`, regardless of the op set proptest
//! generated or the order each replica happened to receive it in. A
//! shrunk-down failing case here is a real convergence bug in `merge-core`,
//! not a test artifact.

use merge_core::{converge, DocState, Lamport, Op, ReplicaId, Rga, Tag};
use proptest::prelude::*;

/// One replica-local action, referencing an existing tag by an
/// out-of-range-safe index (resolved mod the current pool size at replay
/// time) rather than a real `Tag` -- lets proptest generate and shrink plain
/// integers instead of a hand-rolled dependent strategy.
#[derive(Debug, Clone)]
enum ActionKind {
    /// Insert `char` after the tag at `target_idx % pool.len()`, or at the
    /// document start if that resolves to the pool's one-past-the-end
    /// sentinel index.
    Insert(char),
    /// Delete the tag at `target_idx % pool.len()`.
    Delete,
    /// Set `key`/`val` (indices into small fixed alphabets) on the tag at
    /// `target_idx % pool.len()`.
    SetReg(u8, u8),
}

#[derive(Debug, Clone)]
struct Action {
    kind: ActionKind,
    target_idx: usize,
}

fn action_strategy() -> impl Strategy<Value = Action> {
    prop_oneof![
        (prop::char::range('a', 'z'), any::<usize>())
            .prop_map(|(c, idx)| Action { kind: ActionKind::Insert(c), target_idx: idx }),
        any::<usize>().prop_map(|idx| Action { kind: ActionKind::Delete, target_idx: idx }),
        (0u8..3, 0u8..3, any::<usize>())
            .prop_map(|(k, v, idx)| Action { kind: ActionKind::SetReg(k, v), target_idx: idx }),
    ]
}

/// 2-5 replicas, each with 0-8 local actions: the op DAG proptest explores.
fn replicas_strategy() -> impl Strategy<Value = Vec<Vec<Action>>> {
    prop::collection::vec(prop::collection::vec(action_strategy(), 0..8), 2..=5)
}

const REG_KEYS: [&str; 3] = ["color", "weight", "label"];
const REG_VALS: [&str; 3] = ["a", "b", "c"];

/// Deterministic xorshift64, seeded -- used only to build a reproducible
/// per-replica shuffle of the exchanged op list. Not a CRDT concern.
struct Xorshift64(u64);

impl Xorshift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn seeded_shuffle<T>(items: &mut [T], seed: u64) {
    let mut rng = Xorshift64(seed.wrapping_mul(2_685_821_657_736_338_717).wrapping_add(1));
    for i in (1..items.len()).rev() {
        let j = (rng.next_u64() % (i as u64 + 1)) as usize;
        items.swap(i, j);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1000, ..ProptestConfig::default() })]

    #[test]
    fn prop_any_partition_converges(all_actions in replicas_strategy(), shuffle_seed: u64) {
        let n = all_actions.len();
        let mut replicas: Vec<Rga> = (0..n).map(|i| Rga::new(ReplicaId(i as u64 + 1))).collect();

        // Shared ancestor, broadcast to every replica up front so each
        // replica's local chain has a common tag to anchor its own inserts
        // to -- this is setup, not part of the partitioned/concurrent
        // portion the property is about.
        let root_op = replicas[0].insert_after(None, 'r');
        let root = root_op.primary_tag();
        for r in replicas.iter_mut().skip(1) {
            r.apply(root_op.clone());
        }

        // Each replica, fully partitioned from every other, mints its own
        // op DAG -- referencing only the shared root and tags it created
        // itself, exactly what `Rga::insert_after`/`delete` require of a
        // replica that hasn't observed anyone else's ops yet.
        let mut exchanged: Vec<Op> = Vec::new();
        for (i, actions) in all_actions.into_iter().enumerate() {
            let mut pool = vec![root];
            let replica_id = ReplicaId(i as u64 + 1);
            let mut lamport = Lamport(0);

            for action in actions {
                let op = match action.kind {
                    ActionKind::Insert(c) => {
                        let parent = resolve_parent(&pool, action.target_idx);
                        let op = replicas[i].insert_after(parent, c);
                        pool.push(op.primary_tag());
                        op
                    }
                    ActionKind::Delete => {
                        let target = resolve_target(&pool, action.target_idx);
                        replicas[i].delete(target)
                    }
                    ActionKind::SetReg(k, v) => {
                        let node = resolve_target(&pool, action.target_idx);
                        lamport = lamport.tick();
                        let op = Op::SetReg {
                            node,
                            key: REG_KEYS[k as usize % REG_KEYS.len()].to_string(),
                            val: REG_VALS[v as usize % REG_VALS.len()].to_string(),
                            ts: lamport,
                            replica: replica_id,
                        };
                        replicas[i].apply(op.clone());
                        op
                    }
                };
                exchanged.push(op);
            }
        }

        // The partition heals in one boundary: every op from every replica
        // is exchanged with every other, each replica receiving them in its
        // own independently shuffled order (re-applying its own ops too --
        // idempotent, and exercises that path as well).
        for (j, replica) in replicas.iter_mut().enumerate() {
            let mut order = exchanged.clone();
            seeded_shuffle(&mut order, shuffle_seed ^ (j as u64));
            for op in order {
                replica.apply(op);
            }
        }

        let states: Vec<&DocState> = replicas.iter().map(|r| r.state()).collect();
        prop_assert!(
            converge(&states),
            "replicas diverged after exchanging {} ops across {} replicas",
            exchanged.len(),
            n
        );
    }
}

/// Resolves an `Insert`'s parent: `None` (insert at document start) if
/// `target_idx` lands on the pool's one-past-the-end sentinel, else the
/// pool tag at `target_idx % pool.len()`. `pool` is never empty (always
/// seeded with the shared root).
fn resolve_parent(pool: &[Tag], target_idx: usize) -> Option<Tag> {
    let slot = target_idx % (pool.len() + 1);
    if slot == pool.len() {
        None
    } else {
        Some(pool[slot])
    }
}

/// Resolves a `Delete`/`SetReg` target: the pool tag at `target_idx %
/// pool.len()`. `pool` is never empty (always seeded with the shared root).
fn resolve_target(pool: &[Tag], target_idx: usize) -> Tag {
    pool[target_idx % pool.len()]
}
