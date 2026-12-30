# 1. Tagged elements instead of last writer wins

Status: accepted

## Context

Replicas edit the same text while apart and must end up with the same text, whatever order the edits arrive in. No server decides.

## Options

1. **Last writer wins per position or key.** One timestamp per slot; the later write replaces the earlier.
2. **Operational transformation.** Adjust each edit's position for the edits that came before it. In practice this needs a server to fix one order.
3. **A sequence of uniquely tagged elements** (an RGA, the list form of an observed-remove set). Every character gets a tag `(time, author)` that is never used again. An insert names the element it goes after. A delete names the tag it removes.

## Decision

Option 3 for the text, with last writer wins kept for attributes such as `bold`, where replacing the old value is what people expect.

- Among elements inserted after the same one, the newer tag goes first. That is a total order, so every replica places them alike.
- The time in a tag is a Lamport clock: one more than anything the author has seen. Wall clocks are never read. `clippy.toml` bans them from this crate and the simulator, along with hash maps, whose iteration order varies.
- A tag more than 1,000,000 ahead of everything known is refused. Without that, one forged tag could push every clock to the end of its range. A replica that far behind for honest reasons is sent the oldest missing ops first, so it catches up and then accepts the rest.

## Consequences

- Deleting and concurrently retyping the same letter keeps the new letter, because it has a different tag.
- Two people typing at the same spot get their runs one after the other, not interleaved.
- A deleted element has to be remembered until every replica knows about the delete. See the garbage collection argument in [ADR 2](0002-own-log-vs-sqlite.md).

## How the losing option fails

Last writer wins loses edits by design. Two people type at the same position while apart; when they meet, one of the two characters is gone from both screens, and nothing reports it. With wall clocks, the person whose laptop runs slow always loses.

## What this does not prove

The evidence is simulation, not proof. A TLA+ model of the merge and garbage collection rules is future work.
