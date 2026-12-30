// Owns one log file in the origin private file system. Synchronous access
// handles, the only ones that can flush, exist only in workers.
//
// A file is a header and then the records, back to back. The header says how
// many bytes of records count. An append writes the records, flushes, then
// updates the header, flushes: dying anywhere in between leaves the old
// length in force and the unfinished append beyond it, invisible.
//
// The header holds two copies of the length, written in turn, each followed
// by its complement. An update cut short spoils one copy, the older one.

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
  | { do: "open"; doc: string; name: string }
  | { do: "read" }
  | { do: "append"; records: Uint8Array };

export type Reply = { value: unknown } | { error: string };

const HEADER = 16;

class LogFile {
  /** Which of the two copies is current. */
  private copy = 0;
  private length = 0;
  private failed = false;

  constructor(private file: FileSystemSyncAccessHandle) {
    if (file.getSize() < HEADER) {
      // New, or died being created; nothing was ever acknowledged.
      file.truncate(0);
      file.write(new Uint8Array(HEADER), { at: 0 });
      this.commit(0);
      return;
    }
    const header = new DataView(new ArrayBuffer(HEADER));
    file.read(header, { at: 0 });
    const [first, second] = [0, 1].map((copy) => {
      const length = header.getUint32(copy * 8, true);
      const intact = header.getUint32(copy * 8 + 4, true) === ~length >>> 0;
      return intact && HEADER + length <= file.getSize() ? length : -1;
    }) as [number, number];
    this.copy = second > first ? 1 : 0;
    this.length = Math.max(first, second);
    if (this.length < 0) throw new Error("the log's header is damaged");
  }

  read(): Uint8Array {
    const records = new Uint8Array(this.length);
    this.file.read(records, { at: HEADER });
    return records;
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
    bytes.setUint32(4, ~length >>> 0, true);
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

let log: LogFile | undefined;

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
        log = new LogFile(file);
      } catch (error) {
        file.close();
        throw error;
      }
      return;
    }
    case "read":
      return log!.read();
    case "append":
      return log!.append(request.records);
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
      reply = { error: String((error as Error)?.message ?? error) };
    }
    self.postMessage(reply);
  });
};
