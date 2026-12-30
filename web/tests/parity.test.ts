// The native build and the WASM build must agree on every byte, since
// replicas compare states by checksum and logs may move between them.

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { beforeAll, expect, test } from "vitest";
import { Core, initSync } from "../src/core/wasm_bindings.js";

beforeAll(() => {
  initSync({ module: readFileSync(new URL("../src/core/wasm_bindings_bg.wasm", import.meta.url)) });
});

function native(seed: number) {
  const root = fileURLToPath(new URL("../..", import.meta.url));
  const args = ["run", "-q", "-p", "wasm-bindings", "--example", "parity", "--", String(seed)];
  const out = execFileSync("cargo", args, { cwd: root, maxBuffer: 1 << 28 });
  let at = 4;
  const parts: Uint8Array[] = [];
  while (at < out.length) {
    const length = out.readUInt32LE(at);
    parts.push(new Uint8Array(out.subarray(at + 4, at + 4 + length)));
    at += 4 + length;
  }
  const log = parts.pop()!;
  const state = parts.pop()!;
  expect(parts.length).toBe(out.readUInt32LE(0));
  return { frames: parts, state, log };
}

test("test_wasm_parity", { timeout: 300_000 }, () => {
  for (const seed of [1, 2, 3, 4, 5]) {
    const { frames, state, log } = native(seed);
    const core = new Core(9n);
    const records = frames.map((frame) => core.applyOps(frame).records);
    expect(core.size).toBeGreaterThan(1_000);
    expect(Buffer.concat(records).equals(log), `log, seed ${seed}`).toBe(true);
    expect(Buffer.from(core.exportState()).equals(state), `state, seed ${seed}`).toBe(true);
    const recovered = Core.recover(9n, log);
    expect(Buffer.from(recovered.exportState()).equals(state), `recovery, seed ${seed}`).toBe(true);
  }
});

test("damage to a log is reported", () => {
  const core = new Core(1n);
  const { records } = core.splice(0, 0, "abc");
  records[40]! ^= 1;
  expect(() => Core.recover(1n, records)).toThrow(/damaged at byte 0/);
});
