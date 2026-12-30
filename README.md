# sync-core

A shared text document with no server in charge. Every copy accepts edits while offline, comes back from a crash with everything it had saved, and ends up identical to all the others. The merge engine and its storage are Rust, and the same code runs in the browser as WebAssembly.

The hard part is knowing that this is true. So the repository includes a simulator that runs whole groups of replicas on fake networks and fake disks, breaks both, and can replay any failure from a 16-byte seed.

Here it is with garbage collection sabotaged, so that deleted text is forgotten too early:

```console
$ make sim BUG=eager-gc
FAILED at seed 6 of 10000
  seed         0x6ba266d58f0ff2dcaaa2f9591258fdc0
  fingerprint  2a587ec00340bfef
  replica 2 diverged
    expected: "nzujvohtnzpn" …
    actual:   "nzujvhtnzpn" …
  reproduce    make replay SEED=0x6ba266d58f0ff2dcaaa2f9591258fdc0 BUG=eager-gc

$ make replay SEED=0x6ba266d58f0ff2dcaaa2f9591258fdc0 BUG=eager-gc
  …
  t=10286  Acked { replica: 1, by: 2 }
  seed         0x6ba266d58f0ff2dcaaa2f9591258fdc0
  fingerprint  2a587ec00340bfef
  replica 2 diverged
  …
```

One letter is missing from one replica. The replay goes through exactly the same events, on any machine. Without the sabotage, the same seed passes, and so do the 9,999 others.

## Try it

You need [rustup](https://rustup.rs) and Node 20 or later.

```sh
make up       # then open http://localhost:5173 in two tabs
make demo     # the same story, played by a script
make sim      # 10,000 simulated runs
make test     # everything
```

A 90-second tour, after `make up`:

1. Open the page, and use "Open in another tab" for a second one. Type in either.
2. Press "Disconnect" in one, and edit both. Each keeps its own edits.
3. Press "Reconnect". Both show the same text, and each says it is identical to the other.
4. Stop the relay (`pkill -x relay`) and keep typing in both tabs. Reload one: its edits are still there.
5. Start it again (`target/release/relay`). The tabs find each other within a few seconds.

![Three tabs sharing a document. A strip chart below the text has one line per replica. Two of the lines stop while this tab was disconnected, and resume with a spike where the missed edits arrived.](docs/images/strip-chart.png)

## How it fits together

```mermaid
flowchart LR
  subgraph tab["Browser tab"]
    page[Page] --> core["Merge core (WASM)"]
    core -->|1. store| log["Log in OPFS or IndexedDB"]
  end
  subgraph native["Native process"]
    ncore["Merge core"] -->|1. store| nlog["Segments and snapshots"]
  end
  core <-->|2. send| relay["Relay: passes frames on, reads nothing"]
  relay <--> ncore
  sim["Simulator: fake network, disk and clock"] -.->|runs the same code| native
```

| Part | What it does |
|---|---|
| [`merge-core`](crates/merge-core) | The document and its rules. No input or output, no clock. |
| [`log-store`](crates/log-store) | Makes a replica durable: segments, snapshots, recovery. |
| [`sim`](crates/sim) | Runs replicas under faults and checks the outcome. |
| [`relay`](crates/relay) | A WebSocket server that repeats each frame to everyone else on the same document. |
| [`wasm-bindings`](crates/wasm-bindings), [`web`](web) | The merge core for JavaScript, and a page that uses it. |

An edit is stored before anyone hears of it. Each replica regularly sends an acknowledgement that lists what it has, and whoever sees that it lacks something sends that. This one mechanism covers lost messages, long absences and a relay that was restarted.

The native process is a library today: the simulator, the tests and the benchmarks use it, but there is no native editor.

## Measurements

`make slo` runs the measurements and writes this table.

<!-- measurements: written by `make slo` -->

| What | Target | Measured | How |
|---|---|---|---|
| Simulated runs in which every replica converges and recovers | 100% | 100% | 10000 seeds; 66604 crashes, 12514 of them in the middle of a disk operation, and 433255 lost messages |
| Merging one remote op into a 10,000-op history, 99th percentile | < 2 ms | 0.0119 ms | 10000 ops by 3 concurrent authors, each op timed, 50 rounds; median 0.21 µs, 99.9% 25.8 µs; in memory, no disk |
| Opening a store with a 1 GB log and no snapshot | < 5 s | 2.68 s | 937428 edits by one author: 3 characters, then a new 4 kB value for one attribute, and so on; slowest of 3 |
| Opening a store with a million single-character edits and no snapshot | < 5 s | 0.456 s | 70 MB, 1000000 edits by one author, slowest of 3 |

Measured on: Apple M2, 8 cores.

<!-- end of measurements -->

## What is checked

A simulated run has two to five replicas and up to 120 edits. After the faults stop, every replica must show the text that a second, deliberately simple implementation of the rules says it should, and all states must match byte for byte. After every crash, a replica must have everything it had acknowledged.

| What goes wrong | What should happen | Test |
|---|---|---|
| The process dies in the middle of a disk operation | Everything acknowledged is recovered | `sim_kill_midwrite` |
| The power fails, and unflushed writes survive in any combination | The same | `sim_kill_midwrite` |
| A flush fails, and the next one claims success | The store stops, reopens and trusts nothing unflushed | `sim_failed_fsync` |
| The disk is full | The edit is refused, and works once there is space | `sim_enospc` |
| A snapshot is damaged | Recovery falls back to the one before, and the log | `sim_torn_snapshot` |
| Any single bit on disk flips | Everything is still there, or the store says it is damaged | `log_rot_is_never_silent` and two more |
| Replicas are cut off from each other, and one deletes what another builds on | They agree afterwards | `sim_partition_delreinsert` |
| Messages are lost, repeated, reordered or very late | No effect on the result | `sim_dup_delivery`, `sim_reorder`, `sim_slow_relay` |
| Two replicas give different edits the same logical time | The order is the same everywhere | `sim_equal_times` |
| A peer claims a time far in the future | Its op is refused | `sim_lamport_bomb` |
| Deleted text is garbage collected | Nothing that anyone may still refer to is dropped | `sim_gc_safety` |
| The browser deletes a tab's storage | The tab becomes a new replica and is filled by the others | `opfs_evict_rehydrates_from_log` |
| Tabs are closed with edits that never reached anyone | Any tab open on the document, or opened later, takes them over | `an open tab picks up the offline edits of one that is closed` |
| Text is being composed or replaced while remote edits arrive | Only what the user saw and replaced is deleted | `an edit composed while a remote one arrives leaves that one alone` |
| The relay is killed while two tabs are typing | Both keep all edits, and agree once it is back | `edits survive the relay being killed` |

A checker that never fails proves nothing. Three bugs can be switched on (`BUG=lying-disk`, `eager-gc`, `no-resend`), and the tests require that the simulator finds each of them. Bugs it found in this code, with their seeds, are in [`regressions.rs`](crates/sim/tests/regressions.rs).

## Decisions

1. [Tagged elements instead of last writer wins](docs/adr/0001-orset-vs-lww.md)
2. [A log of our own instead of SQLite](docs/adr/0002-own-log-vs-sqlite.md), with the argument for [when deleted text may be forgotten](docs/adr/0002-own-log-vs-sqlite.md#when-a-deleted-element-may-be-forgotten)
3. [One Rust core for native and browser](docs/adr/0003-rust-vs-go-byte-parity.md)
4. [The origin private file system first, IndexedDB second](docs/adr/0004-opfs-vs-indexeddb.md)
5. [The length goes to disk last](docs/adr/0005-length-last-torn-write.md)

## What this does not do

- **No access control.** Anyone who can reach the relay and knows a document's name can read and change it. The relay listens on this machine only unless told otherwise. Web pages may connect only if this machine serves them, or if their origin is named when starting it (`relay 0.0.0.0:8787 https://notes.example`).
- **No proof.** Simulation finds bugs in the runs it plays. It does not show that there are none.
- **No partial copies.** Every replica holds the whole document in memory.
- **No garbage collection in the browser.** It needs a fixed list of members, and tabs come and go. A page's log only grows.
- **No late joiners after garbage collection.** A native group that compacts cannot bring in a new member, or replace one whose disk is damaged, except from a copy of its directory.
- **No format upgrades.** A change to the log or message format would need a converter.
- **One process per log directory.** Nothing enforces this for native replicas. In the browser, a lock does.
- **An edit takes a moment to save.** The page says "saving" until the disk has it, and asks before it closes. A crash in that moment loses the last few keystrokes.
- **HTTPS or localhost only.** Browsers offer the storage and locks this needs to no other page.
- **No rich text.** Attributes merge, but the page does not show them.
