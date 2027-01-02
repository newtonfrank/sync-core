// One replica of one document in this tab: the merge core, its log, and a
// connection to the relay.
//
// The rule everything here follows: ops are stored before anyone is told of
// them. An edit shows at once, but its frame waits for the log, and so does
// an ack, since peers rely on what an ack claims.
//
// Nothing is resent on a timer or kept in an outbox. Every replica regularly
// sends an ack, which lists what it has; whoever sees that a peer lacks
// something sends it. That covers lost frames, long disconnections and a
// relay that forgets everything, all in the same way.

import init, { Core, type Received } from "./core/wasm_bindings.js";
import { DamagedLog, openStorages, type Log, type Storage } from "./store";

const ACK_AFTER_CHANGE = 150;
const ACK_WHEN_IDLE = 2_000;
/** How often to look for logs of tabs that have closed. */
const ADOPT_EVERY = 5_000;
/** A peer not heard from for this long has probably gone. */
const PEER_TIMEOUT = 3 * ACK_WHEN_IDLE;
/** Larger frames are not sent at all: the peers' acks will fetch the
 * contents in pieces. */
const MAX_FRAME = 1 << 20;

export interface Peer {
  heard: number;
  /** Had exactly this replica's state when last heard from. */
  same: boolean;
}

export type Link = "connected" | "connecting" | "disconnected";

export interface SessionEvents {
  /** The text changed because of a peer. */
  text(): void;
  /** `count` ops by `author` were taken in. */
  ops(author: bigint, count: number): void;
  /** Something other than the text changed. */
  status(): void;
}

export class Session {
  readonly peers = new Map<bigint, Peer>();
  link: Link = "connecting";
  /** Set when the log cannot be written. Nothing more is accepted or sent. */
  failure: string | undefined;
  on: SessionEvents = { text() {}, ops() {}, status() {} };

  private socket: WebSocket | undefined;
  private retry = 0;
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
  private ackTimer: ReturnType<typeof setTimeout> | undefined;
  /** Settles when everything so far is stored. */
  private stored: Promise<void> = Promise.resolve();
  /** Records waiting for the write in progress to finish. */
  private waiting: Uint8Array[] = [];
  private writes = 0;
  /** The size of each closed tab's log when it was last taken in. */
  private readonly adopted = new Map<bigint, number>();
  private adopting = false;

  private constructor(
    readonly id: bigint,
    private readonly doc: string,
    private readonly storages: Storage[],
    /** Logs that could not be read and were left alone. */
    private readonly unreadable: Set<bigint>,
    private core: Core,
    private log: Log,
    private url: string,
  ) {}

  static async open(doc: string, relay: string): Promise<Session> {
    await init();
    const storages = await openStorages();
    const { id, core, log, unreadable } = await claimReplica(doc, storages[0]!);
    const url = `${relay}/doc/${encodeURIComponent(doc)}`;
    const session = new Session(id, doc, storages, unreadable, core, log, url);
    await session.adopt();
    session.connect();
    setInterval(() => session.tick(), ACK_WHEN_IDLE);
    setInterval(() => void session.adopt(), ADOPT_EVERY);
    return session;
  }

  get storage(): Storage["kind"] {
    return this.storages[0]!.kind;
  }

  /** How many logs could not be read. */
  get damaged(): number {
    return this.unreadable.size;
  }

  get text(): string {
    return this.core.text();
  }

  /** The current text. `splice` counts positions in it until the next call,
   * whatever arrives meanwhile. */
  show(): string {
    return this.core.show();
  }

  /** Whether there are edits that closing the tab now would lose. */
  get saving(): boolean {
    return this.writes > 0;
  }

  /** The canonical bytes of the state, for comparing replicas. */
  get state(): Uint8Array {
    return this.core.exportState();
  }

  /** Replaces `remove` characters at `index`, counted in code points, of the
   * text last shown. */
  splice(index: number, remove: number, insert: string) {
    if (this.failure) return;
    const change = this.core.splice(index, remove, insert);
    const { records, frame } = change;
    change.free();
    if (records.length === 0) return;
    for (const peer of this.peers.values()) peer.same = false;
    this.on.ops(this.id, remove + [...insert].length);
    this.store(records);
    if (frame.length <= MAX_FRAME) this.sendOnceStored(frame);
    this.ackSoon();
    this.on.status();
  }

  disconnect() {
    clearTimeout(this.retryTimer);
    this.link = "disconnected";
    this.peers.clear();
    this.socket?.close();
    this.socket = undefined;
    this.on.status();
  }

  connect() {
    clearTimeout(this.retryTimer);
    this.link = "connecting";
    const socket = new WebSocket(this.url);
    socket.binaryType = "arraybuffer";
    socket.onopen = () => {
      this.retry = 0;
      this.link = "connected";
      this.sendOnceStored(this.core.ack());
      this.on.status();
    };
    socket.onmessage = ({ data }) => {
      if (this.socket === socket && data instanceof ArrayBuffer) this.receive(new Uint8Array(data));
    };
    socket.onclose = () => {
      if (this.socket !== socket) return;
      this.link = "connecting";
      this.peers.clear();
      const wait = Math.min(5_000, 250 * 2 ** this.retry++) * (0.5 + Math.random() / 2);
      this.retryTimer = setTimeout(() => this.connect(), wait);
      this.on.status();
    };
    this.socket = socket;
    this.on.status();
  }

  // ---

  private receive(frame: Uint8Array) {
    if (this.failure) return;
    let received: Received;
    try {
      received = this.core.applyOps(frame);
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError) this.fail(error);
      return; // not something this version understands
    }
    const { records, authors, peer, behind, ahead, converged, reply } = received;
    received.free();

    if (peer !== undefined) {
      this.peers.set(peer, { heard: Date.now(), same: converged });
      if (reply) this.sendOnceStored(reply);
      // It has something this replica lacks: our ack will ask for it.
      if (ahead || behind > 0) this.ackSoon();
    }
    this.took(records, authors);
    this.on.status();
  }

  private took(records: Uint8Array, authors: BigUint64Array) {
    if (records.length > 0) {
      this.store(records);
      const counts = new Map<bigint, number>();
      for (const author of authors) counts.set(author, (counts.get(author) ?? 0) + 1);
      for (const [author, count] of counts) this.on.ops(author, count);
      this.on.text();
      this.ackSoon();
    }
  }

  /**
   * Takes over the edits of tabs that have closed, which may never have
   * reached anyone. Their logs stay: the next tab to open may become one of
   * those replicas again.
   */
  private async adopt() {
    if (this.adopting) return;
    this.adopting = true;
    for (const storage of this.storages) {
      try {
        for (const id of await storage.list(this.doc)) {
          if (id !== this.id && !this.failure) await this.adoptOne(storage, id);
        }
      } catch (error) {
        console.warn("cannot look for logs of closed tabs now:", error);
      }
    }
    this.adopting = false;
  }

  private absorb(id: bigint, log: Uint8Array) {
    let received: Received;
    try {
      received = this.core.absorb(log);
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError) this.fail(error);
      else this.unreadable.add(id);
      return;
    }
    const { records, authors } = received;
    received.free();
    if (records.length > 0) for (const peer of this.peers.values()) peer.same = false;
    this.took(records, authors);
  }

  private async adoptOne(storage: Storage, id: bigint) {
    const release = await lock(this.doc, id, 0);
    if (!release) return;
    try {
      const log = await storage.open(this.doc, id);
      try {
        if (this.adopted.get(id) !== log.size) this.absorb(id, await log.read());
        this.adopted.set(id, log.size);
      } finally {
        await log.close();
      }
    } catch (error) {
      // Unless it is damaged, the next look may have more luck.
      if (error instanceof DamagedLog) this.unreadable.add(id);
      else console.warn(`the log of replica ${id} cannot be read now:`, error);
    } finally {
      release();
      this.on.status();
    }
  }

  /**
   * Flushing takes longer than a keystroke. So whatever comes in during one
   * write goes into the next together, and the log is never more than two
   * writes behind, however fast the typing.
   */
  private store(records: Uint8Array) {
    this.waiting.push(records);
    if (this.waiting.length > 1) return;
    this.writes += 1;
    this.stored = this.stored.then(async () => {
      const batch = new Blob(this.waiting as Uint8Array<ArrayBuffer>[]);
      this.waiting = [];
      await this.log.append(new Uint8Array(await batch.arrayBuffer()));
      this.writes -= 1;
      this.on.status();
    });
    this.stored.catch((error: Error) => this.fail(error));
  }

  /** From here on, what is in memory and what is stored may differ. */
  private fail(error: Error) {
    if (this.failure) return;
    this.failure = error.message;
    this.disconnect();
  }

  private sendOnceStored(frame: Uint8Array) {
    this.stored.then(
      () => {
        if (this.socket?.readyState === WebSocket.OPEN) {
          this.socket.send(frame as Uint8Array<ArrayBuffer>);
        }
      },
      () => {}, // not stored, so not sent
    );
  }

  private ackSoon() {
    this.ackTimer ??= setTimeout(() => {
      this.ackTimer = undefined;
      if (this.link === "connected") this.sendOnceStored(this.core.ack());
    }, ACK_AFTER_CHANGE);
  }

  private tick() {
    const cutoff = Date.now() - PEER_TIMEOUT;
    for (const [id, peer] of this.peers) if (peer.heard < cutoff) this.peers.delete(id);
    this.ackSoon();
    this.on.status();
  }
}

// --- Which replica is this tab? --------------------------------------------

/**
 * Picks the replica this tab will be: the one it was before a reload, else
 * any that no tab is using, else a new one.
 *
 * A replica id is only ever used together with its log. Without the log
 * there is no telling which sequence numbers it has used, so if the browser
 * has evicted the log, the id goes with it.
 */
async function claimReplica(doc: string, storage: Storage) {
  const remembered = `replica of ${doc}`;
  const mine = sessionStorage.getItem(remembered);
  const existing = await storage.list(doc);
  existing.sort((a, b) => Number(b.toString() === mine) - Number(a.toString() === mine));

  const unreadable = new Set<bigint>();
  for (const id of existing) {
    const release = await lock(doc, id, id.toString() === mine ? patience() : 0);
    if (!release) continue;
    let log: Log | undefined;
    try {
      log = await storage.open(doc, id);
      const core = Core.recover(id, await log.read());
      sessionStorage.setItem(remembered, id.toString());
      return { id, core, log, unreadable };
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError) throw error;
      console.error(`replica ${id} of "${doc}" cannot be opened:`, error);
      if (log || error instanceof DamagedLog) unreadable.add(id);
      await log?.close();
      release();
    }
  }

  const id = crypto.getRandomValues(new BigUint64Array(1))[0]!;
  // Without locks, a duplicate of this tab could write as the same author.
  if (!(await lock(doc, id, 0))) throw new Error("this browser refuses to lock the replica");
  const log = await storage.open(doc, id);
  sessionStorage.setItem(remembered, id.toString());
  return { id, core: new Core(id), log, unreadable };
}

/**
 * How long to wait for the lock on the replica this tab was before. After a
 * reload only the old page can have it, and a slow computer may take seconds
 * to end that page. Otherwise this tab may be a duplicate, whose original
 * keeps the lock for good.
 */
function patience(): number {
  const [page] = performance.getEntriesByType("navigation") as PerformanceNavigationTiming[];
  return page?.type === "reload" ? 5_000 : 500;
}

/** Takes the lock on a replica, until this page goes away or the returned
 * function is called. Returns nothing if someone else has it. */
function lock(doc: string, id: bigint, wait: number): Promise<(() => void) | undefined> {
  return new Promise((resolve) => {
    const name = `sync-core/${doc}/${id}`;
    const options = wait ? { signal: AbortSignal.timeout(wait) } : { ifAvailable: true };
    navigator.locks
      .request(name, options, (held) => {
        if (held === null) return resolve(undefined);
        return new Promise<void>((release) => resolve(release));
      })
      .catch(() => resolve(undefined));
  });
}
