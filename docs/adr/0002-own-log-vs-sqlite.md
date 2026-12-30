# 2. A log of our own instead of SQLite

Status: accepted

## Context

Anything a replica has told its peers must survive a crash of the process and a loss of power. Otherwise it comes back, uses the same sequence number for a different edit, and its peers discard that edit as a duplicate. The two never agree again.

## Options

1. **SQLite in WAL mode.** Mature, and tested far beyond what this project could do.
2. **An append-only log with snapshots,** written for this.

## Decision

Option 2. For a product, SQLite would be the better choice. Here the storage layer is part of what the project is about, and owning it means the simulator can stand in for the disk at every single operation: fail it, cut it short, or lose power around it.

- Ops go to numbered segment files. [ADR 5](0005-length-last-torn-write.md) covers how one is written.
- A checkpoint writes the state to `N.snap` and a manifest that vouches for it. The previous one is kept, with the log after it, so a damaged snapshot costs time and not data.
- Damage is an error, never something to cut off and carry on from.
- After a failed flush nothing more is accepted until the store is reopened, and reopening writes the last record again. The operating system may show data it has failed to write, and may report the next flush as a success.

## Consequences

About 800 lines of code to maintain, without indexes or queries, and one process per directory with nothing to enforce it. Each edit costs two flushes.

## How the losing option fails

It would not lose data. It would move the interesting half of the problem out of reach: a test could only check that SQLite is SQLite.

## When a deleted element may be forgotten

Compaction drops deleted elements for good and turns everything up to a time *W*, the watermark, into a plain list. That must never change what anyone sees, now or later. Two things could go wrong.

**A later op might refer to a forgotten element.** Every member of a document regularly says up to which time it has everything from everyone (its *complete* time). *W* is the smallest of these. So every member has seen every delete up to *W*, and cannot create new ops that refer to what was deleted. Ops created before a member saw the delete are the remaining danger. So a member's statement counts only once this replica holds everything that member had written when it made it.

**A later insert might need a neighbour that is gone.** Its tag has a time above *W*, since its author had seen everything up to *W*. Newer tags go before older ones, so it lands directly after the element it names, ahead of everything in the list. The forgotten neighbours would not have been consulted.

This holds for a fixed list of members. If one never returns, *W* stops moving and nothing more is forgotten. That is safe, but the memory is never freed. Browser tabs come and go, so the web app does not compact at all.

The simulator checks this on 6,000 seeds in every test run (`sim_gc_safety`). With a watermark that ignores the peers (`make sim BUG=eager-gc`), it finds a lost letter within a few seeds.
