# 4. The origin private file system first, IndexedDB second

Status: accepted

## Context

A tab's edits must survive a reload, a crash and a dead network. That takes storage which can say when data has reached the disk.

## Options

1. **`localStorage`:** synchronous, about 5 MB, no promise about durability.
2. **IndexedDB:** everywhere, transactional, and `durability: "strict"` waits for the disk.
3. **The origin private file system (OPFS):** real files. `createSyncAccessHandle` gives a worker exclusive access and a `flush`.

## Decision

OPFS, with IndexedDB where OPFS is refused. The page tries OPFS by using it, not by looking at the browser's name.

The plan for this project assumed that Firefox lacks OPFS. That is out of date: all three major engines have it. The fallback is still needed, because private windows may refuse it. WebKit does so in its private contexts, and there the page falls back and passes the same tests.

- **One log per replica.** Two tabs must never write as the same author. A tab holds a lock on its replica for as long as it lives, so a duplicated tab gets a new one.
- **A closed tab strands nothing.** The next tab to open takes over a replica that no tab is using, with its unsent edits.
- **An id is only used together with its log.** If the browser reclaims the space, the id goes too: without the log there is no telling which sequence numbers it has used. The tab starts as a new replica and is filled by any other that is online.
- **A whole append counts or none of it.** The file begins with two copies of its valid length, updated in turn after the data has been flushed.
- **Typing is faster than flushing.** Edits made during one write go into the next together. Until this was added, closing a tab right after typing could lose most of a word. The page now also asks before closing while something is unsaved.

## Consequences

A browser may still evict everything for a site it considers unused. A document that exists only in one browser is not backed up.

## How the losing option fails

`localStorage` has no way to say that data is safe, so the page would tell its peers about edits that a crash could still take back.
