// Durable, append-only logs, one per replica.
//
// Each replica of each document has its own log, because the merge core
// needs every author's ops in sequence: two tabs must never write as the same
// author. Logs live in the origin private file system, or in IndexedDB where
// that is unavailable (some private windows, older browsers).

import type { Reply, Request } from "./opfs-worker";

/** The log itself is broken; trying again will not help. */
export class DamagedLog extends Error {}

export interface Log {
  /** Grows with every append. */
  readonly size: number;
  /** Everything appended so far. */
  read(): Promise<Uint8Array>;
  /** Resolves once `records` will survive a crash: all of them or none. */
  append(records: Uint8Array): Promise<void>;
  /** Lets others open it. */
  close(): Promise<void>;
}

export interface Storage {
  readonly kind: "opfs" | "indexeddb";
  /** Replicas of `doc` that have a log here. */
  list(doc: string): Promise<bigint[]>;
  /** Opens a replica's log, creating it if there is none. */
  open(doc: string, replica: bigint): Promise<Log>;
}

/**
 * Every storage there is, the one to write to first. The other may hold logs
 * from when the first was refused.
 */
export async function openStorages(): Promise<Storage[]> {
  const first = await openStorage();
  if (first.kind === "indexeddb") return [first];
  try {
    return [first, await openStorage("indexeddb")];
  } catch {
    return [first];
  }
}

export async function openStorage(kind?: Storage["kind"]): Promise<Storage> {
  if (kind !== "indexeddb") {
    try {
      return await OpfsStorage.open();
    } catch (error) {
      if (kind === "opfs") throw error;
    }
  }
  return IdbStorage.open();
}

/** Fixed width, so that names are unambiguous. */
const nameOf = (replica: bigint) => replica.toString(16).padStart(16, "0");

// --- Origin private file system -------------------------------------------

/** Talks to the worker, the only place where flushing a file is possible. */
class OpfsStorage implements Storage {
  readonly kind = "opfs";
  private waiting: ((reply: Reply) => void)[] = [];

  private constructor(private worker: Worker) {
    worker.onmessage = ({ data }: MessageEvent<Reply>) => this.waiting.shift()?.(data);
    worker.onerror = (event) => {
      const error = event.message || "the storage worker failed to start";
      for (const settle of this.waiting.splice(0)) settle({ error, damaged: false });
    };
  }

  static async open(): Promise<OpfsStorage> {
    const worker = new Worker(new URL("./opfs-worker.ts", import.meta.url), { type: "module" });
    const storage = new OpfsStorage(worker);
    try {
      await storage.call({ do: "probe" });
      return storage;
    } catch (error) {
      worker.terminate();
      throw error;
    }
  }

  /** Requests are answered in order. */
  private call(request: Request): Promise<unknown> {
    return new Promise((resolve, reject) => {
      this.waiting.push((reply) => {
        if (!("error" in reply)) resolve(reply.value);
        else reject(reply.damaged ? new DamagedLog(reply.error) : new Error(reply.error));
      });
      this.worker.postMessage(request);
    });
  }

  async list(doc: string): Promise<bigint[]> {
    const names = (await this.call({ do: "list", doc })) as string[];
    return names.map((name) => BigInt(`0x${name}`));
  }

  async open(doc: string, replica: bigint): Promise<Log> {
    const name = nameOf(replica);
    let size = (await this.call({ do: "open", doc, name })) as number;
    return {
      get size() {
        return size;
      },
      read: () => this.call({ do: "read", doc, name }) as Promise<Uint8Array>,
      append: async (records) => {
        await this.call({ do: "append", doc, name, records });
        size += records.length;
      },
      close: async () => void (await this.call({ do: "close", doc, name })),
    };
  }
}

// --- IndexedDB -------------------------------------------------------------

const LOGS = "logs";
const CHUNKS = "chunks";

class IdbStorage implements Storage {
  readonly kind = "indexeddb";

  private constructor(private db: IDBDatabase) {}

  static async open(): Promise<IdbStorage> {
    const request = indexedDB.open("sync-core", 1);
    request.onupgradeneeded = () => {
      request.result.createObjectStore(LOGS); // [doc, name] => true
      request.result.createObjectStore(CHUNKS); // [doc, name, n] => bytes
    };
    return new IdbStorage(await result(request));
  }

  async list(doc: string): Promise<bigint[]> {
    const keys = await result(
      this.db.transaction(LOGS).objectStore(LOGS).getAllKeys(IDBKeyRange.bound([doc], [doc, []])),
    );
    return keys.map((key) => BigInt(`0x${(key as string[])[1]}`));
  }

  async open(doc: string, replica: bigint): Promise<Log> {
    const name = nameOf(replica);
    const chunks = IDBKeyRange.bound([doc, name], [doc, name, []]);
    await this.write(LOGS, true, [doc, name]);
    let next = await result(this.db.transaction(CHUNKS).objectStore(CHUNKS).count(chunks));
    return {
      get size() {
        return next;
      },
      read: async () => {
        const store = this.db.transaction(CHUNKS).objectStore(CHUNKS);
        const parts = (await result(store.getAll(chunks))) as Uint8Array<ArrayBuffer>[];
        return new Uint8Array(await new Blob(parts).arrayBuffer());
      },
      append: async (records) => {
        await this.write(CHUNKS, records, [doc, name, next]);
        next += 1;
      },
      close: async () => {},
    };
  }

  private write(store: string, value: unknown, key: IDBValidKey): Promise<void> {
    return new Promise((resolve, reject) => {
      // "strict" waits for the disk, as `flush` does for files.
      const tx = this.db.transaction(store, "readwrite", { durability: "strict" });
      tx.objectStore(store).put(value, key);
      tx.oncomplete = () => resolve();
      tx.onabort = () => reject(tx.error ?? new Error("the write was aborted"));
    });
  }
}

function result<T>(request: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}
