# sync-core — Local-First Sync Core

*Systems & correctness stream. Rust core + TS/WASM binding.*

> Numbers below are **acceptance thresholds this repo must hit**, not measured results — they are gates, not claims.

## §1 — Thesis & Hiring Signal
> "This person can reason about concurrency they cannot see, and they built the machine that proves it."

Unlocks: infrastructure/storage platform, **L5/L6**. Kills the doubt that a full-stack dev only understands correctness at the granularity of an ORM transaction. The signal is not "built a CRDT" — it is "built a deterministic simulator that replays a convergence bug byte-for-byte from a seed."

## §2 — Architecture & Stack
Directed graph:

```
browser store (TS/WASM) --local mutation--> merge core (Rust)
merge core --append--> log segment (mmap'd file)
merge core --checkpoint--> snapshot + manifest
peer A merge core <--CRDT ops over WebSocket/QUIC--> relay --fanout--> peer B merge core
sim harness --seeded schedule--> {N in-proc merge cores} --divergence check--> assert
```

- **Merge core:** Rust 1.83, compiled to a native lib and to `wasm32-unknown-unknown`. Rejected Go: no `#![no_std]`-style control over allocation in the hot merge path, and I want the *same* bytes in native and WASM builds — Go's WASM GC pauses make byte-parity between server and browser harder to guarantee.
- **Log:** custom append-only segments, `fsync` on segment rotation, CRC32C per record. Rejected SQLite WAL: it solves durability but hides the log semantics I want to *own and test*; the whole point is that the storage layer is mine.
- **Browser store:** OPFS via `createSyncAccessHandle` (primary), IndexedDB fallback for Firefox parity. Rejected localStorage: no transactional durability, 5 MB ceiling.
- **Transport:** WebSocket over a tiny relay (Rust, `tokio` 1.4x); relay is dumb (no merge logic) so split-brain is a *client* property, provable offline.
- **Cost envelope:** demo = one relay process on a $5/mo VM + laptop. 1000× (say 50k concurrent docs) = relay is stateless and horizontally shardable by doc-id hash; the cost driver is fanout bandwidth, not compute.

## §3 — The Hard Problem
**The invariant:** any two replicas that have observed the same set of operations produce byte-identical state, and a crash at *any* instruction boundary leaves recoverable state — never a torn record that reads as valid.

**Why the naive version violates it:** last-writer-wins on a `HashMap<Key, (Value, Timestamp)>` looks convergent until you interleave a concurrent delete and re-insert of the same key across a partition. Concrete: replica A inserts `k=1@t2`, deletes `k@t3`; replica B, partitioned, inserts `k=2@t2` (same wall clock, skewed). On heal, LWW compares `t3(delete) > t2(insert)` on A but B never saw the delete and keeps `k=2`. The two diverge and *stay* diverged — there is no later op to reconcile them. Torn-write variant: crash between writing a record's length prefix and its payload leaves a segment whose next read consumes garbage as a length.

**The mechanism:** an add-wins OR-Set / RGA-style structure where every element carries a unique `(replica_id, counter)` tag; deletes are tombstones over *tags*, not keys, so concurrent re-insert has a distinct tag and survives. Log records are length-prefixed + CRC'd + written with the length *last* (write payload, fsync, write length+CRC, fsync) so a torn write is detected as a short/failed-CRC record and truncated at recovery.

**The argument it's correct:** deterministic simulation testing (DST). A single-threaded scheduler owns virtual time, drives N merge cores in one process, and injects seeded partitions, message reorder/dup/drop, and `process_kill` (drop a core's in-memory state, recover from log only). Property checked after `heal()`: `∀ i,j: state_i == state_j` byte-for-byte, and `recovered_state == pre_crash_committed_state`. Every failing seed is a 16-byte value that reproduces the exact interleaving. This is the FoundationDB/TigerBeetle method, scoped to a laptop.

## §4 — Data Model & Contracts
Log record (on disk):

```
[u32 payload_len][u8 op_type][u64 lamport][u128 tag][payload…][u32 crc32c]
                                                                 ^ written last
```

- Snapshot manifest: `{ snapshot_id, up_to_lamport, segment_hashes[], gc_watermark }`. Recovery = load newest snapshot with valid manifest, replay segments after `up_to_lamport`.
- Op wire contract (CBOR): `{ v:1, replica_id, lamport, tag, op }`. `op ∈ {ins, del, ins_after}`. Idempotency: applying an op whose `(replica_id, counter)` is already present is a no-op — dedup is intrinsic, not bolted on.
- **Error taxonomy:** *retryable* = transport drop (resend from lamport watermark). *terminal* = CRC failure on a synced record (truncate + surface data-loss event). *poison* = op referencing a tag never seen and outside causal range → quarantine, do not apply, log seed.
- Isolation: single-writer per replica, so no in-process isolation level needed; cross-replica consistency is the CRDT itself (strong eventual consistency).

## §5 — Failure Atlas
| Trigger | Detection | Blast radius | Recovery | Test |
|---|---|---|---|---|
| Process kill mid-append | Short/failed-CRC tail record | One replica, uncommitted op | Truncate to last valid, replay | `sim_kill_midwrite` |
| Network partition + concurrent del/reinsert | Divergence assert post-heal | 2+ replicas | OR-Set tag survives | `sim_partition_delreinsert` |
| Clock skew (t2 == t2) | N/A (must not depend on wall clock) | Would corrupt LWW | Lamport, not wall time | `sim_clock_skew` |
| Duplicate op delivery | Tag already present | None | Intrinsic no-op | `sim_dup_delivery` |
| Reordered ops (child before parent) | Missing causal parent | One op | Buffer until parent, else poison | `sim_reorder` |
| Disk full on fsync | `ENOSPC` from write | One replica stalls | Backpressure, refuse new ops | `sim_enospc` |
| Torn snapshot write | Manifest hash mismatch | Snapshot unusable | Fall back to prior snapshot + log | `sim_torn_snapshot` |
| GC compacts a live tombstone | Post-GC divergence assert | Silent data loss | Safety watermark blocks it | `sim_gc_safety` |
| OPFS handle lost (tab evicted) | Handle exception | Browser replica | Rehydrate from log + resync | `sim_opfs_evict` |
| Slow relay (10s delay) | Heartbeat timeout | Sync latency only | SWR from local store | `sim_slow_relay` |
| **Novel:** malicious peer forges lamport far in future | Lamport ceiling check | Would poison causal order | Reject ops beyond `local+window` | `sim_lamport_bomb` |

## §6 — Proof of Competency (README spine)
Order: (1) one-sentence thesis + the failing-seed GIF; (2) architecture diagram; (3) `make sim SEED=0xdeadbeef` reproduces a known bug; (4) SLO table; (5) ADR log; (6) GC safety argument; (7) "What this does NOT do"; (8) 90-second demo.

- **First screenful:** the diagram above + a terminal recording of `make sim` finding a divergence, printing a seed, and `make replay SEED=…` reproducing it identically. That stops scrolling.
- **Bench harness:** `make bench-merge` — *measures* p99 merge latency for a 10k-op history on a 4-core M-series laptop under `criterion`. **Threshold: p99 < 2 ms/op, recovery of a 1 GB log < 5 s, or the storage layout is wrong.** `make sim` runs 10k seeds in CI.
- **SLO table:** convergence (target: 100% of 10k seeds / method: DST assert), recovery correctness (100% / kill-replay diff), merge p99 (<2 ms / criterion).
- **ADR log (5):** OR-Set vs LWW; own log vs SQLite; Rust vs Go for byte-parity; OPFS vs IndexedDB primary; length-last vs journaling for torn-write safety.
- **What this does NOT do:** no auth, no access control, no partial-replica sync (every peer holds the whole doc), no schema migration of the op format across breaking versions.
- **90-second demo:** open two tabs, kill network in devtools, edit both, re-enable — watch convergence; then hard-kill the relay mid-edit and show local edits survive and resync.

## §7 — Adversarial Close
- *"How do you know it converges, not just that it hasn't diverged yet?"* → the 10k-seed DST suite + property assert; a hole remains — it is not a machine-checked proof (state honestly: TLA+ spec is future work).
- *"When is GC actually safe?"* → `sim_gc_safety` + the watermark proof in README §6.
- *"What happens on a torn write?"* → length-last layout + `sim_torn_snapshot`.
