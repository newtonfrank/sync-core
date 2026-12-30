# 5. The length goes to disk last

Status: accepted

## Context

A crash can stop a write anywhere. After it, the last record in the log may be incomplete. That record was never acknowledged and can be dropped. A record that *was* acknowledged and has since been damaged must not be. On disk, both look like a record that does not add up.

## Options

1. **A journal:** write everything twice, first to a side file.
2. **Length first, then data, and a checksum.** One flush. An incomplete record and a damaged one look the same.
3. **Everything but the length, flush, then the length, flush.**

## Decision

Option 3.

```
[u32 length][u8 kind][u64 time][u128 tag][payload][u32 CRC32C]
 step 2      step 1
```

The order means something: if the length is there, the rest had been flushed before it. So for the last record of the log:

| Length | The rest | What happened |
|---|---|---|
| zero | bad | Interrupted during step 1. Dropped; nobody was told about it. |
| anything | intact | The length was cut short or damaged. Repaired, since the end of the file gives it away. |
| not zero | bad | Damaged after it was committed. Reported. |

A bad record anywhere else is damage, always.

The first version wrote the length *and* the checksum last. A review found that damage to the last record was then taken for an interrupted write, and an acknowledged edit was silently dropped. `crates/sim/tests/rot.rs` flips one bit in each of 9,000 stores and would catch it now.

## Consequences

- Two flushes per record.
- Not noticed: records that vanish whole, leaving no bad one behind, unless the author's sequence numbers show a gap. That takes a disk which loses data it has flushed.
- An incomplete record whose text contains the bytes of a valid one is reported as damage. That errs towards refusing to open.

## How the losing options fail

Option 2 has to guess. Guess "interrupted", and damage deletes acknowledged edits. Guess "damaged", and every badly timed crash needs a person to fix it. A journal gives the right answer, but it writes everything twice to protect a format that can protect itself.
