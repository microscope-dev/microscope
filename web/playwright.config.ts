import { availableParallelism } from "node:os";

import { defineConfig, devices } from "@playwright/test";

export default defineConfig({
  testDir: "e2e",
  testIgnore: process.env.MICROSCOPE_E2E_SOAK === "1" ? [] : [/soak\.spec\.ts/u],
  globalSetup: "./e2e/setup.ts",
  fullyParallel: true,
  workers: Math.max(1, Math.floor(availableParallelism() / 3)),
  forbidOnly: true,
  retries: 0,
  timeout: 15_000,
  expect: { timeout: 5_000 },
  reporter: [["list"]],
  use: { trace: "retain-on-failure" },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"], channel: "chromium" } },
    ...(process.env.PLAYWRIGHT_FIREFOX === "1"
      ? [{ name: "firefox", use: { ...devices["Desktop Firefox"] } }]
      : []),
  ],
});
