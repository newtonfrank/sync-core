import { defineConfig } from "vitest/config";

export default defineConfig({
  build: { target: "es2023" },
  worker: { format: "es" },
  // macOS leaves "._" companions next to files on some volumes.
  test: { include: ["tests/**/*.test.ts"], exclude: ["**/._*"], environment: "node" },
});
