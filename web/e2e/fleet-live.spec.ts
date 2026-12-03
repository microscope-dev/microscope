import type { Page, Route } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { recordingFleet } from "./fleet";
import { orgByApi, someoneElse } from "./orgs";
import { expectAccessible, skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

// A real agent needs a few seconds to record, post, and be ingested.
test.describe.configure({ timeout: 60_000 });

const STREAM = "**/api/query/stream";

const status = (page: Page) => page.locator("output[data-stream]");

/** Waits until the flamegraph holds the recorded program's hot function. */
async function seesHotFunction(page: Page) {
  const flame = page.getByRole("application", { name: "Fleet flamegraph" });
  await expect(flame).toBeVisible({ timeout: 30_000 });
  await page.getByLabel("Search frames").fill("hot_function");
  await expect(page.getByText(/^[1-9][\d.]*% of samples match$/u)).toBeVisible();
}

test("samples from a recording agent stream into the workspace within seconds", async ({
  page,
  auth,
}) => {
  const fleet = await recordingFleet(page, auth);
  try {
    // Long tasks on the page while it streams; the first answer's work counts too.
    await page.addInitScript(() => {
      const seen: number[] = [];
      (window as unknown as { longTasks: number[] }).longTasks = seen;
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          seen.push(entry.duration);
        }
      }).observe({ type: "longtask", buffered: false });
    });
    const started = Date.now();
    await page.goto(`${auth.origin}/app/profiler/live?org=${fleet.org}&range=15m&refresh=5s`);
    await expect(status(page)).toHaveText(/^Live/u);
    await seesHotFunction(page);
    const seconds = (Date.now() - started) / 1000;

    // Even one bucket shows as a minute, not an instant.
    const overTime = page.getByRole("application", { name: "Fleet over time" });
    await expect(overTime).toBeVisible();
    const summary = await overTime.evaluate(
      (canvas) =>
        document.querySelector(`[id="${canvas.getAttribute("aria-describedby")}"]`)?.textContent ??
        "",
    );
    // A window of a millisecond prints milliseconds; a bucket of a minute does not.
    expect(summary).toMatch(/ from \S+ to \S+\./u);
    expect(summary).not.toMatch(/\d\.\d{3}\b/u);
    const longTasks = await page.evaluate(
      () => (window as unknown as { longTasks?: number[] }).longTasks ?? [],
    );
    test.info().annotations.push({
      type: "live",
      description: `data in ${seconds.toFixed(1)}s; long tasks ${JSON.stringify(longTasks.map((each) => Math.round(each)))}`,
    });
    await expectAccessible(page);
  } finally {
    await fleet.stop();
  }
});

test("a dropped stream reconnects and the data comes back", async ({ page, auth }) => {
  const fleet = await recordingFleet(page, auth);
  try {
    let calls = 0;
    // The first stream ends after its status event, as a proxy cutting the connection would.
    await page.context().route(STREAM, async (route: Route) => {
      calls += 1;
      if (calls === 1) {
        await route.fulfill({
          status: 200,
          contentType: "text/event-stream",
          body: 'event: status\ndata: {"serverTimeNs":1,"watchedMachines":0,"newestDataNs":null}\n\n',
        });
      } else {
        await route.continue();
      }
    });
    await page.goto(`${auth.origin}/app/profiler/live?org=${fleet.org}&range=15m&refresh=5s`);
    await expect(status(page)).toHaveText(/^Reconnecting/u);
    await seesHotFunction(page);
    await expect(status(page)).toHaveText(/^Live/u);
    expect(calls).toBeGreaterThanOrEqual(2);
  } finally {
    await fleet.stop();
  }
});

test("a stream that answers 500 recovers once services does", async ({ page, auth }) => {
  const fleet = await recordingFleet(page, auth);
  try {
    let failing = true;
    await page.context().route(STREAM, async (route: Route) => {
      await (failing
        ? route.fulfill({ status: 500, contentType: "application/json", body: '{"error":"boom"}' })
        : route.continue());
    });
    await page.goto(`${auth.origin}/app/profiler/live?org=${fleet.org}&range=15m&refresh=5s`);
    await expect(status(page)).toHaveText(/^Reconnecting/u);
    await expect(page.getByText("Waiting for the fleet…").first()).toBeVisible();
    failing = false;
    await seesHotFunction(page);
    await expect(status(page)).toHaveText(/^Live/u);
  } finally {
    await fleet.stop();
  }
});

test("someone outside the org is told so in every pane, and someone signed out signs in", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Closed "));
  const stranger = await someoneElse(browser, auth);
  try {
    await stranger.page.goto(`${auth.origin}/app/profiler/live?org=${org}`);
    await expect(status(stranger.page)).toHaveText("Stopped");
    const why = stranger.page.getByText(
      "There is no such fleet, or you are not in its organization.",
    );
    await expect(why.first()).toBeVisible();
    await expect(stranger.page.getByText("Waiting for the fleet…")).toHaveCount(0);
    await expectAccessible(stranger.page);
  } finally {
    await stranger.close();
  }

  await page.context().clearCookies();
  await page.goto(`${auth.origin}/app/profiler/live?org=${org}`);
  await expect(page).toHaveURL(/\/app\/login\?next=%2Fapp%2Fprofiler%2Flive/u);
});
