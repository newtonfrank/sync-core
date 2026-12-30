import { defineConfig } from "vitest/config";

export default defineConfig({
  build: { target: "es2023" },
  worker: { format: "es" },
  test: { include: ["tests/**/*.test.ts"], environment: "node" },
});
