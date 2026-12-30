import { defineConfig, devices } from "@playwright/test";

const RELAY = 8799;

export default defineConfig({
  testDir: "tests",
  testMatch: /.*\.spec\.ts$/,
  testIgnore: /\/\._/,
  timeout: 60_000,
  fullyParallel: true,
  workers: 2,
  forbidOnly: !!process.env["CI"],
  reporter: "list",
  use: { baseURL: "http://localhost:5199", trace: "retain-on-failure" },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    { name: "firefox", use: { ...devices["Desktop Firefox"] } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
  webServer: [
    {
      command: "node node_modules/vite/bin/vite.js --port 5199 --strictPort",
      url: "http://localhost:5199",
      env: { VITE_RELAY: `ws://localhost:${RELAY}` },
    },
    // For every test but the one that kills its relay, which runs its own.
    { command: `../target/release/relay 127.0.0.1:${RELAY}`, port: RELAY },
  ],
});
