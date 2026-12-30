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
import { openStorage, type Log, type Storage } from "./store";

const ACK_AFTER_CHANGE = 150;
const ACK_WHEN_IDLE = 2_000;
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

  private constructor(
    readonly id: bigint,
    readonly storage: Storage["kind"],
    /** How many logs could not be read and were left alone. */
    readonly damaged: number,
    private core: Core,
    private log: Log,
    private url: string,
  ) {
    this.connect();
    setInterval(() => this.tick(), ACK_WHEN_IDLE);
  }

  static async open(doc: string, relay: string, kind?: Storage["kind"]): Promise<Session> {
    await init();
    const storage = await openStorage(kind);
    const { id, core, log, damaged } = await claimReplica(doc, storage);
    const url = `${relay}/doc/${encodeURIComponent(doc)}`;
    return new Session(id, storage.kind, damaged, core, log, url);
  }

  get text(): string {
    return this.core.text();
  }

  /** Whether there are edits that closing the tab now would lose. */
  get saving(): boolean {
    return this.writes > 0;
  }

  /** The canonical bytes of the state, for comparing replicas. */
  get state(): Uint8Array {
    return this.core.exportState();
  }

  /** Replaces `remove` characters at `index`, counted in code points. */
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
    } catch {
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
    if (records.length > 0) {
      this.store(records);
      const counts = new Map<bigint, number>();
      for (const author of authors) counts.set(author, (counts.get(author) ?? 0) + 1);
      for (const [author, count] of counts) this.on.ops(author, count);
      this.on.text();
      this.ackSoon();
    }
    this.on.status();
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
    });
    this.stored.catch((error: Error) => {
      if (this.failure) return;
      this.failure = error.message;
      this.disconnect();
    });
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
 * any that no tab is using, else a new one. Closing a tab therefore strands
 * nothing: the next tab to open carries on where it stopped.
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

  let damaged = 0;
  for (const id of existing) {
    // A page being reloaded may take a moment to let go of its lock.
    if (!(await lock(doc, id, id.toString() === mine ? 500 : 0))) continue;
    try {
      const log = await storage.open(doc, id);
      const core = Core.recover(id, await log.read());
      sessionStorage.setItem(remembered, id.toString());
      return { id, core, log, damaged };
    } catch (error) {
      console.error(`replica ${id} of "${doc}" cannot be opened:`, error);
      damaged += 1;
    }
  }

  const id = crypto.getRandomValues(new BigUint64Array(1))[0]!;
  // Without locks, a duplicate of this tab could write as the same author.
  if (!(await lock(doc, id, 0))) throw new Error("this browser refuses to lock the replica");
  const log = await storage.open(doc, id);
  sessionStorage.setItem(remembered, id.toString());
  return { id, core: new Core(id), log, damaged };
}

/** Takes the lock on a replica for as long as this page lives. */
function lock(doc: string, id: bigint, wait: number): Promise<boolean> {
  return new Promise((resolve) => {
    const name = `sync-core/${doc}/${id}`;
    const options = wait ? { signal: AbortSignal.timeout(wait) } : { ifAvailable: true };
    navigator.locks
      .request(name, options, (held) => {
        resolve(held !== null);
        return held && new Promise(() => {});
      })
      .catch(() => resolve(false));
  });
}
