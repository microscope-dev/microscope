import { availableParallelism } from "node:os";

import { defineConfig, devices } from "@playwright/test";

// Linux needs full Chromium (`channel: "chromium"`) so wild Wasm reads trap instead of crashing
// `headless_shell`; headless macOS without a display crashes full Chromium in AppKit/CVDisplayLink.
const chromiumUse =
  process.platform === "darwin"
    ? { ...devices["Desktop Chrome"] }
    : { ...devices["Desktop Chrome"], channel: "chromium" };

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
  projects: [{ name: "chromium", use: chromiumUse }],
});
