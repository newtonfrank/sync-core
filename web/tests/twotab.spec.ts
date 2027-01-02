import { spawn, type ChildProcess } from "node:child_process";
import { connect } from "node:net";
import { expect, test, type BrowserContext, type Page } from "./browser";

let n = 0;
const freshDoc = () => `${test.info().project.name}-${process.pid}-${Date.now()}-${n++}`;

async function open(context: BrowserContext, doc: string): Promise<Page> {
  const page = await context.newPage();
  await page.goto(`/?doc=${doc}`);
  await expect(text(page)).toBeEnabled();
  return page;
}

const text = (page: Page) => page.getByRole("textbox");
const status = (page: Page) => page.getByRole("status");
const id = (page: Page) => page.evaluate(() => String(window.session!.id));
const state = (page: Page) => page.evaluate(() => [...window.session!.state].join());

async function type(page: Page, where: "start" | "end", what: string) {
  await text(page).evaluate((field: HTMLTextAreaElement, where) => {
    field.focus();
    const at = where === "start" ? 0 : field.value.length;
    field.setSelectionRange(at, at);
  }, where);
  await page.keyboard.type(what);
}

const saved = (page: Page) => expect.poll(() => page.evaluate(() => window.session!.saving)).toBe(false);

/** All pages show the same, and it is the same down to the last byte. */
async function expectConverged(pages: Page[]) {
  for (const page of pages) await expect(status(page)).toContainText("✓ Identical", { timeout: 20_000 });
  const states = await Promise.all(pages.map(state));
  expect(new Set(states).size).toBe(1);
  const texts = await Promise.all(pages.map((page) => text(page).inputValue()));
  expect(new Set(texts).size).toBe(1);
  return texts[0]!;
}

test("two_tabs_partition_then_converge", async ({ context }) => {
  const doc = freshDoc();
  const [a, b] = [await open(context, doc), await open(context, doc)];
  await type(a, "end", "shared ");
  await expect(text(b)).toHaveValue("shared ");

  await a.getByRole("button", { name: "Disconnect" }).click();
  await expect(status(a)).toContainText("Disconnected");
  await type(a, "end", "from a 🦀");
  await type(b, "start", "from b, ");
  await b.keyboard.press("Delete"); // the "s" of "shared"
  await expect(text(a)).toHaveValue("shared from a 🦀");
  await expect(text(b)).toHaveValue("from b, hared ");

  await a.getByRole("button", { name: "Reconnect" }).click();
  expect(await expectConverged([a, b])).toBe("from b, hared from a 🦀");
});

test.describe("with a relay of its own", () => {
  let port: number;
  let relay: ChildProcess;

  async function startRelay() {
    relay = spawn("../target/release/relay", [`127.0.0.1:${port}`], { stdio: "ignore" });
    await expect
      .poll(() => new Promise((resolve) => {
        const socket = connect(port, "127.0.0.1", () => resolve(true)).on("error", () => resolve(false));
        socket.on("connect", () => socket.destroy());
      }))
      .toBe(true);
  }

  test.beforeEach(async ({ context }) => {
    port = 8_800 + test.info().parallelIndex;
    await startRelay();
    await context.addInitScript((port) => {
      window.WebSocket = class extends WebSocket {
        constructor(url: string | URL) {
          super(String(url).replace(/:\d+/, `:${port}`));
        }
      };
    }, port);
  });

  test.afterEach(() => void relay.kill("SIGKILL"));

  test("edits survive the relay being killed in the middle of them", async ({ context }) => {
    const doc = freshDoc();
    const [a, b] = [await open(context, doc), await open(context, doc)];
    const typing = [type(a, "end", "a".repeat(200)), type(b, "end", "b".repeat(200))];
    await expect(text(b)).toHaveValue(/a/);
    relay.kill("SIGKILL");
    await Promise.all(typing);
    await expect(status(a)).toContainText("not answering");

    // One of them even goes away and comes back in the meantime.
    const before = await text(a).inputValue();
    await saved(a);
    await a.reload();
    await expect(text(a)).toHaveValue(before);

    await startRelay();
    const final = await expectConverged([a, b]);
    expect(final.replaceAll("b", "")).toBe("a".repeat(200));
    expect(final.replaceAll("a", "")).toBe("b".repeat(200));
  });

  test("the edits of a tab closed while offline reach the next one to open", async ({ context }) => {
    const doc = freshDoc();
    const a = await open(context, doc);
    relay.kill("SIGKILL");
    await type(a, "end", "do not lose me");
    await saved(a);
    const was = await id(a);
    await a.close();
    const b = await open(context, doc);
    await expect(text(b)).toHaveValue("do not lose me");
    expect(await id(b)).toBe(was);
  });
});

test("opfs_evict_rehydrates_from_log", async ({ context }) => {
  const doc = freshDoc();
  const a = await open(context, doc);
  await type(a, "end", "kept");
  await saved(a);
  const [was, bytes] = [await id(a), await state(a)];

  // Memory goes, the log stays: same replica, same state.
  await a.reload();
  await expect(text(a)).toHaveValue("kept");
  expect([await id(a), await state(a)]).toEqual([was, bytes]);

  // The log goes too, as when a browser reclaims space: the id must go with
  // it, and the text comes back from the other replica.
  const b = await open(context, doc);
  await expectConverged([a, b]);
  await a.goto("/tests/blank.html");
  await a.evaluate(async ([doc, id]) => {
    const root = await navigator.storage.getDirectory();
    const files = await (await root.getDirectoryHandle("sync-core")).getDirectoryHandle(`doc-${doc}`);
    const name = `${BigInt(id!).toString(16).padStart(16, "0")}.log`;
    for (let left = 20; ; left--) {
      try {
        return await files.removeEntry(name);
      } catch (error) {
        if (left === 0) throw error; // the closing page may still hold it
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    }
  }, [doc, was]);
  await a.goto(`/?doc=${doc}`);
  await expect(text(a)).toHaveValue("kept");
  expect(await id(a)).not.toBe(was);
  expect(await expectConverged([a, b])).toBe("kept");
});

test("a reloaded tab stays the same replica when its old page is slow to go", async ({ context }) => {
  const doc = freshDoc();
  const a = await open(context, doc);
  await type(a, "end", "mine");
  await saved(a);
  const was = await id(a);

  // Stands in for the old page: next in line for its lock, and in no hurry.
  const slow = await context.newPage();
  await slow.goto("/tests/blank.html");
  await slow.evaluate(async (name) => {
    void navigator.locks.request(name, () => new Promise((release) => setTimeout(release, 2_000)));
    while (!(await navigator.locks.query()).pending!.some((lock) => lock.name === name)) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
  }, `sync-core/${doc}/${was}`);

  await a.reload();
  await expect(text(a)).toHaveValue("mine");
  expect(await id(a)).toBe(was);
});

/** OPFS is only reachable through a worker. */
const withoutOpfs = (context: BrowserContext) =>
  context.addInitScript(() => {
    window.Worker = class {
      constructor() {
        throw new Error("not in this browser");
      }
    } as unknown as typeof Worker;
  });

test("without OPFS the page keeps its log in IndexedDB", async ({ context }) => {
  await withoutOpfs(context);
  const doc = freshDoc();
  const [a, b] = [await open(context, doc), await open(context, doc)];
  expect(await a.evaluate(() => window.session!.storage)).toBe("indexeddb");
  await type(a, "end", "still here");
  await expectConverged([a, b]);
  await saved(a);
  await a.reload();
  await expect(text(a)).toHaveValue("still here");
});

for (const kind of ["opfs", "indexeddb"]) {
  test(`a duplicated tab is a replica of its own, with ${kind}`, async ({ context }) => {
    if (kind === "indexeddb") await withoutOpfs(context);
    const a = await open(context, freshDoc());
    await type(a, "end", "one");
    // The new tab starts with a copy of this one's session storage.
    const opened = context.waitForEvent("page");
    await a.getByRole("link", { name: "Open in another tab" }).click();
    const b = await opened;
    await expect(text(b)).toHaveValue("one");
    expect(await b.evaluate(() => window.session!.storage)).toBe(kind);
    expect(await id(b)).not.toBe(await id(a));
    await type(b, "end", " two");
    expect(await expectConverged([a, b])).toBe("one two");
  });
}

test("saving keeps up with typing, and leaving waits for it", async ({ context }) => {
  const a = await open(context, freshDoc());
  const { writes, records } = await a.evaluate(async () => {
    const session = window.session!;
    const log = (session as unknown as { log: { append(records: Uint8Array): Promise<void> } }).log;
    const append = log.append.bind(log);
    let writes = 0;
    log.append = async (records) => {
      writes += 1;
      await new Promise((resolve) => setTimeout(resolve, 100)); // a slow disk
      return append(records);
    };
    for (let i = 0; i < 50; i++) {
      session.splice(i, 0, "x");
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    const leaving = new Event("beforeunload", { cancelable: true });
    if (dispatchEvent(leaving)) throw new Error("nothing would have stopped the tab from closing");
    while (session.saving) await new Promise((resolve) => setTimeout(resolve, 10));
    if (!dispatchEvent(new Event("beforeunload", { cancelable: true }))) throw new Error("still asking");
    return { writes, records: session.text.length };
  });
  expect(records).toBe(50);
  expect(writes).toBeLessThan(10);
  await a.reload();
  await expect(text(a)).toHaveValue("x".repeat(50));
});

test("a page that cannot lock its replica does not open", async ({ context }) => {
  // Otherwise two tabs might write as the same author.
  await context.addInitScript(() => {
    // On the prototype, because WebKit may make a new `navigator.locks` and forget what was put on the old one.
    LockManager.prototype.request = () => Promise.reject(new DOMException("no", "SecurityError"));
  });
  const page = await context.newPage();
  await page.goto(`/?doc=${freshDoc()}`);
  await expect(page.getByRole("alert")).toContainText("cannot be opened");
  await expect(text(page)).toBeDisabled();
});

test("one tab picks up the offline edits of all that were closed", async ({ context }) => {
  const doc = freshDoc();
  const [a, b] = [await open(context, doc), await open(context, doc)];
  for (const [page, word] of [[a, "one"], [b, "two"]] as const) {
    await page.getByRole("button", { name: "Disconnect" }).click();
    await type(page, "end", word);
    await saved(page);
  }
  await a.close();
  await b.close();
  const c = await open(context, doc);
  await expect(text(c)).toHaveValue(/^(onetwo|twoone)$/);
  await c.reload();
  await expect(text(c)).toHaveValue(/^(onetwo|twoone)$/);
});

test("an open tab picks up the offline edits of one that is closed", async ({ context }) => {
  const doc = freshDoc();
  const [a, b] = [await open(context, doc), await open(context, doc)];
  for (const page of [a, b]) await page.getByRole("button", { name: "Disconnect" }).click();
  await type(a, "end", "not lost");
  await saved(a);
  await a.close();
  await expect(text(b)).toHaveValue("not lost", { timeout: 15_000 });
});

/** What the tests below need of a session's insides. */
interface Insides {
  adopting: boolean;
  adopt(): Promise<void>;
  storages: { open(doc: string, id: bigint): Promise<unknown> }[];
  core: { applyOps(frame: Uint8Array): unknown };
  receive(frame: Uint8Array): void;
}

test("a closed tab's log is looked at again when it has grown", async ({ context }) => {
  const doc = freshDoc();
  const a = await open(context, doc);
  const c = await open(context, doc);
  for (const page of [a, c]) await page.getByRole("button", { name: "Disconnect" }).click();
  await type(c, "end", "one");
  await saved(c);
  const was = await id(c);
  await c.close();
  await expect(text(a)).toHaveValue("one", { timeout: 15_000 });

  // All of this between two looks.
  const looking = (on: boolean) =>
    a.evaluate((on) => void ((window.session as unknown as Insides).adopting = !on), on);
  await looking(false);
  const again = await open(context, doc);
  expect(await id(again)).toBe(was);
  await again.getByRole("button", { name: "Disconnect" }).click();
  await type(again, "end", " two");
  await saved(again);
  await again.close();
  await looking(true);
  await expect(text(a)).toHaveValue("one two", { timeout: 15_000 });
});

test("a log that cannot be read for a moment is read later", async ({ context }) => {
  const doc = freshDoc();
  const a = await open(context, doc);
  await a.getByRole("button", { name: "Disconnect" }).click();
  await a.evaluate(() => {
    const [storage] = (window.session as unknown as Insides).storages;
    const open = storage!.open.bind(storage);
    let failures = 0;
    storage!.open = async (doc, id) => {
      if (failures++ === 0) throw new Error("busy");
      (window as unknown as { retried: boolean }).retried = true;
      return open(doc, id);
    };
  });
  const c = await open(context, doc);
  await c.getByRole("button", { name: "Disconnect" }).click();
  await type(c, "end", "patience");
  await saved(c);
  await c.close();
  await expect(text(a)).toHaveValue("patience", { timeout: 20_000 });
  expect(await a.evaluate(() => window.session!.damaged)).toBe(0);
});

test("after a crash of the merge core nothing more is sent", async ({ context }) => {
  const a = await open(context, freshDoc());
  await a.evaluate(() => {
    const session = window.session as unknown as Insides;
    session.core.applyOps = () => {
      throw new WebAssembly.RuntimeError("unreachable");
    };
    session.receive(new Uint8Array(1));
  });
  await expect(status(a)).toHaveText("Stopped");
  await expect(text(a)).not.toBeEditable();
});

test("taking over a closed tab's edits ends being identical", async ({ context }) => {
  const doc = freshDoc();
  const [a, b, c] = [await open(context, doc), await open(context, doc), await open(context, doc)];
  await type(a, "end", "x");
  await expectConverged([a, b, c]);
  for (const page of [a, b]) {
    await page.evaluate(() => void ((window.session as unknown as Insides).adopting = true));
  }
  await c.getByRole("button", { name: "Disconnect" }).click();
  await type(c, "end", "y");
  await saved(c);
  await c.close();
  await expectConverged([a, b]);
  const same = await a.evaluate(async () => {
    const session = window.session as unknown as Insides;
    session.adopting = false;
    await session.adopt();
    return [...window.session!.peers.values()].map((peer) => peer.same);
  });
  expect(same).not.toContain(true);
  await expect(text(b)).toHaveValue("xy");
  expect(await expectConverged([a, b])).toBe("xy");
});

test("a damaged log is let go of, and reported once", async ({ context }) => {
  const doc = freshDoc();
  const a = await open(context, doc);
  await type(a, "end", "abc");
  await saved(a);
  const was = await id(a);
  await a.goto("/tests/blank.html");
  await a.evaluate(async ([doc, id]) => {
    const root = await navigator.storage.getDirectory();
    const files = await (await root.getDirectoryHandle("sync-core")).getDirectoryHandle(`doc-${doc}`);
    const name = `${BigInt(id!).toString(16).padStart(16, "0")}.log`;
    const file = await files.getFileHandle(name);
    const bytes = new Uint8Array(await (await file.getFile()).arrayBuffer());
    bytes[60]! ^= 1;
    const out = await file.createWritable();
    await out.write(bytes);
    await out.close();
  }, [doc, was]);
  const b = await open(context, doc);
  await expect(b.getByRole("alert")).toContainText("damaged");
  expect(await id(b)).not.toBe(was);
  const held = () =>
    b.evaluate(async () => (await navigator.locks.query()).held!.map((lock) => lock.name));
  await expect.poll(held).toEqual([`sync-core/${doc}/${await id(b)}`]);
  await b.waitForTimeout(6_000); // past the next look at closed tabs' logs
  expect(await b.evaluate(() => window.session!.damaged)).toBe(1);
});

test("an edit composed while a remote one arrives leaves that one alone", async ({ context }) => {
  const doc = freshDoc();
  const [a, b] = [await open(context, doc), await open(context, doc)];
  await type(a, "end", "abc");
  await expect(text(b)).toHaveValue("abc");
  // As an input method does it: "b" is replaced step by step.
  const compose = (event: string, value?: string) =>
    text(a).evaluate((field: HTMLTextAreaElement, [event, value]) => {
      if (value !== undefined) {
        field.value = value!;
        field.setSelectionRange(2, 2);
      }
      field.dispatchEvent(new Event(event!));
    }, [event, value] as const);
  await compose("compositionstart");
  await compose("input", "azc");
  await text(b).evaluate((field: HTMLTextAreaElement) => {
    field.focus();
    field.setSelectionRange(1, 1);
  });
  await b.keyboard.type("X");
  await a.waitForTimeout(500);
  await expect(text(a)).toHaveValue("azc"); // not disturbed
  // Nor is it saved yet, or safe to close.
  await expect(a.getByRole("listitem").first()).toContainText("saving");
  const mayLeave = () => a.evaluate(() => dispatchEvent(new Event("beforeunload", { cancelable: true })));
  expect(await mayLeave()).toBe(false);
  await compose("input", "a\u5b57c");
  await compose("compositionend");
  expect(await expectConverged([a, b])).toMatch(/^a(X\u5b57|\u5b57X)c$/);
});

test("of two equal letters, the one that was deleted goes", async ({ context }) => {
  const doc = freshDoc();
  const [a, b] = [await open(context, doc), await open(context, doc)];
  await type(a, "end", "aa");
  await expect(text(b)).toHaveValue("aa");
  await a.getByRole("button", { name: "Disconnect" }).click();
  await type(a, "start", "");
  await a.keyboard.press("Delete"); // the first
  await type(b, "end", "");
  await b.keyboard.press("Backspace"); // the second
  await a.getByRole("button", { name: "Reconnect" }).click();
  expect(await expectConverged([a, b])).toBe("");
});

test("a click counts even if the status changes in the middle of it", async ({ context }) => {
  const a = await open(context, freshDoc());
  await a.getByRole("button", { name: "Disconnect" }).hover();
  await a.mouse.down();
  await a.evaluate(() => window.session!.on.status());
  await a.mouse.up();
  await expect(a.getByRole("button", { name: "Reconnect" })).toBeVisible();
});

test("the page does not claim to have saved what it has not", async ({ context }) => {
  const a = await open(context, freshDoc());
  const pen = a.getByRole("listitem").first();
  await a.evaluate(() => {
    const { log } = window.session as unknown as { log: { append(): Promise<void> } };
    log.append = () =>
      new Promise((_, reject) => {
        (window as unknown as { fail(): void }).fail = () => reject(new Error("the disk is full"));
      });
  });
  await type(a, "end", "x");
  await expect(pen).toContainText("saving");
  await a.waitForFunction(() => "fail" in window);
  await a.evaluate(() => (window as unknown as { fail(): void }).fail());
  await expect(pen).toContainText("not saved");
});

test("a remote edit does not move the cursor away from its text", async ({ context }) => {
  const doc = freshDoc();
  const [a, b] = [await open(context, doc), await open(context, doc)];
  await type(a, "end", "world");
  await expect(text(b)).toHaveValue("world");
  await text(a).evaluate((field: HTMLTextAreaElement) => field.setSelectionRange(3, 3));
  await type(b, "start", "hello ");
  await expect(text(a)).toHaveValue("hello world");
  await a.keyboard.type("!");
  expect(await expectConverged([a, b])).toBe("hello wor!ld");
});

test("when saving fails, editing stops and nobody is told of the edit", async ({ context }) => {
  const doc = freshDoc();
  const [a, b] = [await open(context, doc), await open(context, doc)];
  await type(a, "end", "saved");
  await expectConverged([a, b]);
  await a.evaluate(() => {
    const session = window.session as unknown as { log: { append(): Promise<void> } };
    session.log.append = () => Promise.reject(new Error("the disk is full"));
  });
  await type(a, "end", "X");
  await expect(a.getByRole("alert")).toContainText("no longer save");
  await expect(text(a)).not.toBeEditable();
  await type(b, "end", " and well");
  await b.waitForTimeout(2_500); // more than one round of acks
  await expect(text(b)).toHaveValue("saved and well");
});
