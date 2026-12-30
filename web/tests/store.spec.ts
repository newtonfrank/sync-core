import { expect, test, type Page } from "./browser";

/** Not a valid file name as it is. */
let DOC: string;
test.beforeEach(() => void (DOC = `store test/ü ${crypto.randomUUID()}`));

/** Appends chunks to a replica's log, creating it if needed. */
async function append(page: Page, kind: "opfs" | "indexeddb", id: string, chunks: number[][]) {
  await page.evaluate(
    async ([doc, kind, id, chunks]) => {
      const { openStorage } = await import("/src/store.ts" as string);
      const log = await (await openStorage(kind)).open(doc, BigInt(id));
      for (const chunk of chunks) await log.append(new Uint8Array(chunk));
    },
    [DOC, kind, id, chunks] as const,
  );
}

async function read(page: Page, kind: "opfs" | "indexeddb", id: string) {
  return page.evaluate(
    async ([doc, kind, id]) => {
      const { openStorage } = await import("/src/store.ts" as string);
      const storage = await openStorage(kind);
      const known = (await storage.list(doc)).map(String);
      return { known, bytes: [...(await (await storage.open(doc, BigInt(id))).read())] };
    },
    [DOC, kind, id] as const,
  );
}

/** Changes the bytes of a log behind the store's back. */
async function tamper(page: Page, edits: { at: number; bytes: number[] }[]) {
  await page.evaluate(
    async ([doc, edits]) => {
      const source = `onmessage = async ({ data: [doc, edits] }) => {
        let dir = await navigator.storage.getDirectory();
        for (const name of ["sync-core", "doc-" + encodeURIComponent(doc)]) dir = await dir.getDirectoryHandle(name);
        const file = await (await dir.getFileHandle("0000000000000007.log")).createSyncAccessHandle();
        for (const { at, bytes } of edits) file.write(new Uint8Array(bytes), { at: at < 0 ? file.getSize() : at });
        file.close();
        postMessage(0);
      }`;
      const worker = new Worker(URL.createObjectURL(new Blob([source])));
      await new Promise((resolve, reject) => {
        worker.onmessage = resolve;
        worker.onerror = reject;
        worker.postMessage([doc, edits]);
      });
    },
    [DOC, edits] as const,
  );
}

const blank = (page: Page) => page.goto("/tests/blank.html");

for (const kind of ["opfs", "indexeddb"] as const) {
  test(`${kind}_append_survives_reload`, async ({ page }) => {
    await blank(page);
    await append(page, kind, "7", [[1, 2, 3], [4], []]);
    await blank(page);
    await append(page, kind, "7", [[5, 6]]);
    await blank(page);
    expect(await read(page, kind, "7")).toEqual({ known: ["7"], bytes: [1, 2, 3, 4, 5, 6] });
    // Logs of different replicas are separate, and any 64-bit id will do.
    const big = String(2n ** 64n - 1n);
    await append(page, kind, big, [[9]]);
    await blank(page);
    const { known, bytes } = await read(page, kind, big);
    expect(known.sort()).toEqual([big, "7"].sort());
    expect(bytes).toEqual([9]);
  });
}

test("indexeddb_fallback_matches_opfs", async ({ page }) => {
  await blank(page);
  const chunks = [[1, 2, 3], [4, 5], Array.from({ length: 5_000 }, (_, i) => i % 256)];
  for (const kind of ["opfs", "indexeddb"] as const) await append(page, kind, "7", chunks);
  await blank(page);
  expect(await read(page, "indexeddb", "7")).toEqual(await read(page, "opfs", "7"));
});

// Creation writes both header copies, and the two appends copy 0 and copy 1.
// Each is eight bytes: copy 1, at offset 8, is the newest.

test("an append that was cut short is ignored", async ({ page }) => {
  await blank(page);
  await append(page, "opfs", "7", [[1, 2], [3, 4]]);
  await blank(page);
  await tamper(page, [{ at: -1, bytes: [9, 9, 9] }]);
  await blank(page);
  expect((await read(page, "opfs", "7")).bytes).toEqual([1, 2, 3, 4]);
  // And the log goes on from there.
  await blank(page);
  await append(page, "opfs", "7", [[5]]);
  await blank(page);
  expect((await read(page, "opfs", "7")).bytes).toEqual([1, 2, 3, 4, 5]);
});

for (const [which, at] of [["older", 0], ["newer", 8]] as const) {
  test(`damage to the ${which} copy of the length loses nothing`, async ({ page }) => {
    await blank(page);
    await append(page, "opfs", "7", [[1, 2], [3, 4]]);
    await blank(page);
    await tamper(page, [{ at, bytes: [0x40] }]);
    await blank(page);
    expect((await read(page, "opfs", "7")).bytes).toEqual([1, 2, 3, 4]);
    await blank(page);
    await append(page, "opfs", "7", [[5]]);
    await blank(page);
    expect((await read(page, "opfs", "7")).bytes).toEqual([1, 2, 3, 4, 5]);
  });
}

/** The first bytes of a log, as they are on disk. */
const header = (page: Page, id: string) =>
  page.evaluate(async ([doc, name]) => {
    let dir = await navigator.storage.getDirectory();
    for (const name of ["sync-core", `doc-${encodeURIComponent(doc!)}`]) dir = await dir.getDirectoryHandle(name);
    const file = await (await dir.getFileHandle(`${name}.log`)).getFile();
    return [...new Uint8Array(await file.slice(0, 16).arrayBuffer())];
  }, [DOC, id.padStart(16, "0")]);

test("a length of which only some bytes were written does not count", async ({ page }) => {
  const records = Array.from({ length: 300 }, (_, i) => i % 251);
  await blank(page);
  await append(page, "opfs", "8", []);
  await append(page, "opfs", "7", [records.slice(0, 200), records.slice(200)]);
  await blank(page);
  const [empty, full] = [await header(page, "8"), await header(page, "7")];
  // Copy 1 went from 0 to 300; of that, one byte of each half arrived.
  const torn = empty.slice(8);
  for (const i of [1, 5]) torn[i] = full[8 + i]!;
  await tamper(page, [{ at: 8, bytes: torn }]);
  await blank(page);
  expect((await read(page, "opfs", "7")).bytes).toEqual(records);
});

test("a log whose header is beyond repair is refused", async ({ page }) => {
  await blank(page);
  await append(page, "opfs", "7", [[1, 2]]);
  await blank(page);
  await tamper(page, [{ at: 0, bytes: Array(16).fill(0xaa) }]);
  await blank(page);
  await expect(read(page, "opfs", "7")).rejects.toThrow(/header is damaged/);
});
