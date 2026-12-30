// Owns log files in the origin private file system. Synchronous access
// handles, the only ones that can flush, exist only in workers.
//
// A file is a header and then the records, back to back. The header says how
// many bytes of records count. An append writes the records, flushes, then
// updates the header, flushes: dying anywhere in between leaves the old
// length in force and the unfinished append beyond it, invisible.
//
// The header holds two copies of the length, written in turn, each followed
// by a checksum of it. An update cut short, or damage, spoils one copy.

// TypeScript only declares these for projects that contain nothing but workers.
interface FileSystemSyncAccessHandle {
  read(into: ArrayBufferView, options: { at: number }): number;
  write(from: ArrayBufferView, options: { at: number }): number;
  truncate(size: number): void;
  getSize(): number;
  flush(): void;
  close(): void;
}
declare global {
  interface FileSystemFileHandle {
    createSyncAccessHandle(): Promise<FileSystemSyncAccessHandle>;
  }
}

export type Request =
  | { do: "probe" }
  | { do: "list"; doc: string }
  | { do: "open" | "read" | "close"; doc: string; name: string }
  | { do: "append"; doc: string; name: string; records: Uint8Array };

export type Reply = { value: unknown } | { error: string; damaged: boolean };

class Damaged extends Error {}

/** Mixes all bits of the length into each of the checksum's, so that no
 * combination of old and new bytes passes for a length. */
function checksum(length: number): number {
  let h = length ^ 0x9e3779b9;
  h = Math.imul(h ^ (h >>> 16), 0x85ebca6b);
  h = Math.imul(h ^ (h >>> 13), 0xc2b2ae35);
  return (h ^ (h >>> 16)) >>> 0;
}

const HEADER = 16;

class LogFile {
  /** Which of the two copies is current. */
  private copy = 0;
  length = 0;
  private failed = false;

  constructor(private file: FileSystemSyncAccessHandle) {
    const header = new DataView(new ArrayBuffer(HEADER));
    file.read(header, { at: 0 });
    const present = file.getSize() - HEADER;
    const copies = [0, 1].map((copy) => {
      const length = header.getUint32(copy * 8, true);
      return header.getUint32(copy * 8 + 4, true) === checksum(length) ? length : -1;
    }) as [number, number];
    const longest = Math.max(...copies);

    if (present <= 0 && longest <= 0) {
      // New, or died being created; nothing was ever acknowledged.
      file.truncate(0);
      file.write(new Uint8Array(HEADER), { at: 0 });
      this.copy = 1;
      this.commit(0);
      this.commit(0);
      return;
    }
    if (longest < 0 || longest > present) throw new Damaged("the log's header is damaged");
    this.copy = copies[1] > copies[0] ? 1 : 0;
    if (Math.min(...copies) >= 0) {
      // Whatever lies beyond is an append that never finished.
      this.length = longest;
      file.truncate(HEADER + longest);
    } else {
      // The spoiled copy may have been the newer one, and records missed here
      // may have been sent. The header is only touched once all records are
      // flushed, so everything present counts; damage to it will show.
      this.commit(present);
    }
  }

  read(): Uint8Array {
    const records = new Uint8Array(this.length);
    this.file.read(records, { at: HEADER });
    return records;
  }

  close() {
    this.file.close();
  }

  append(records: Uint8Array) {
    if (this.failed) throw new Error("an earlier write failed");
    try {
      const at = HEADER + this.length;
      if (this.file.write(records, { at }) !== records.length) throw new Error("the disk is full");
      this.file.flush();
      this.commit(this.length + records.length);
    } catch (error) {
      this.failed = true; // what the file holds now is anyone's guess
      throw error;
    }
  }

  private commit(length: number) {
    const copy = 1 - this.copy;
    const bytes = new DataView(new ArrayBuffer(8));
    bytes.setUint32(0, length, true);
    bytes.setUint32(4, checksum(length), true);
    if (this.file.write(bytes, { at: copy * 8 }) !== 8) throw new Error("the disk is full");
    this.file.flush();
    this.copy = copy;
    this.length = length;
  }
}

async function folder(doc: string): Promise<FileSystemDirectoryHandle> {
  const root = await navigator.storage.getDirectory();
  const all = await root.getDirectoryHandle("sync-core", { create: true });
  // Not every document name is a valid file name.
  return all.getDirectoryHandle(`doc-${encodeURIComponent(doc)}`, { create: true });
}

/** A page that has just gone away may hold on to its file a little longer. */
async function access(file: FileSystemFileHandle): Promise<FileSystemSyncAccessHandle> {
  for (let attempt = 0; ; attempt++) {
    try {
      return await file.createSyncAccessHandle();
    } catch (error) {
      if (attempt === 20 || (error as Error).name !== "NoModificationAllowedError") throw error;
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
}

const logs = new Map<string, LogFile>();
const keyOf = ({ doc, name }: { doc: string; name: string }) => `${name} ${doc}`;

async function handle(request: Request): Promise<unknown> {
  switch (request.do) {
    case "probe": {
      const root = await navigator.storage.getDirectory();
      const name = `probe-${crypto.randomUUID()}`;
      const file = await access(await root.getFileHandle(name, { create: true }));
      file.close();
      return root.removeEntry(name);
    }
    case "list": {
      const names: string[] = [];
      for await (const name of (await folder(request.doc)).keys()) {
        if (/^[0-9a-f]{16}\.log$/.test(name)) names.push(name.slice(0, 16));
      }
      return names;
    }
    case "open": {
      const files = await folder(request.doc);
      const file = await access(await files.getFileHandle(`${request.name}.log`, { create: true }));
      try {
        const log = new LogFile(file);
        logs.set(keyOf(request), log);
        return log.length;
      } catch (error) {
        file.close();
        throw error;
      }
    }
    case "read":
      return logs.get(keyOf(request))!.read();
    case "append":
      return logs.get(keyOf(request))!.append(request.records);
    case "close":
      logs.get(keyOf(request))!.close();
      logs.delete(keyOf(request));
      return;
  }
}

// One request at a time, in order.
let last: Promise<void> = Promise.resolve();
self.onmessage = ({ data }: MessageEvent<Request>) => {
  last = last.then(async () => {
    let reply: Reply;
    try {
      reply = { value: await handle(data) };
    } catch (error) {
      const damaged = error instanceof Damaged;
      reply = { error: String((error as Error)?.message ?? error), damaged };
    }
    self.postMessage(reply);
  });
};
