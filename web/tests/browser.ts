// Playwright's `test`, with one difference: WebKit treats ordinary test
// contexts like private windows, which have no origin private file system.
// To test that path there, it gets a profile on disk.

import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test as base } from "@playwright/test";

export { expect, type BrowserContext, type Page } from "@playwright/test";

export const test = base.extend({
  context: async ({ context, browserName, playwright, baseURL }, use) => {
    if (browserName !== "webkit") return use(context);
    const profile = mkdtempSync(join(tmpdir(), "sync-core-webkit-"));
    const persistent = await playwright.webkit.launchPersistentContext(profile, { baseURL });
    await use(persistent);
    await persistent.close();
    rmSync(profile, { recursive: true, force: true });
  },
});
