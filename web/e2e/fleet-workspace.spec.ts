import type { Page } from "@playwright/test";

import { expect, test } from "./accounts";
import { recordingFleet } from "./fleet";
import { expectAccessible, expectNoHorizontalOverflow, skipServices, VIEWPORTS } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

// A real agent needs a few seconds to record, post, and be ingested.
test.describe.configure({ timeout: 90_000 });

const bar = (page: Page) => page.getByRole("group", { name: "Fleet scope" });
const params = (page: Page) => new URL(page.url()).searchParams;
const machines = (page: Page) =>
  page.getByRole("list", { name: "Machines, furthest from the median first" });

/** Opens the live workspace and waits for the recording machine to show up. */
async function openFleet(page: Page, origin: string, org: number, hostname: string, extra = "") {
  await page.setViewportSize(VIEWPORTS.desktop);
  await page.goto(`${origin}/app/profiler/live?org=${org}&range=15m&refresh=5s${extra}`);
  await expect(machines(page).getByRole("button", { name: new RegExp(hostname, "u") })).toBeVisible(
    { timeout: 30_000 },
  );
}

test("brushing Over Time zooms in, and picking a machine filters to it", async ({ page, auth }) => {
  const fleet = await recordingFleet(page, auth);
  try {
    await openFleet(page, auth.origin, fleet.org, fleet.hostname);
    await expect(page.getByText(`peak host (${fleet.hostname})`)).toBeVisible();

    const chart = page.getByRole("application", { name: "Fleet over time" });
    const box = await chart.boundingBox();
    if (!box) {
      throw new Error("the chart has no box");
    }
    const y = box.y + box.height / 2;
    await page.mouse.move(box.x + box.width * 0.5, y);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width * 0.8, y, { steps: 5 });
    await page.mouse.up();
    await expect(page).toHaveURL(/[?&]range=\d+-\d+(&|$)/u);
    await page.goBack();
    await expect(page).toHaveURL(/[?&]range=15m(&|$)/u);

    const row = machines(page).getByRole("button", { name: new RegExp(fleet.hostname, "u") });
    await row.click();
    await expect(page).toHaveURL(new RegExp(`filter=host\\.name%3A${fleet.hostname}`, "u"));
    await expect(bar(page).getByRole("button", { name: /^Filter host\.name/u })).toHaveText(
      `host.name=${fleet.hostname}`,
    );
    // The new scope streams again, and the machine stays picked.
    await expect(row).toHaveAttribute("aria-pressed", "true", { timeout: 30_000 });
    await row.click();
    await expect(page).not.toHaveURL(/filter=/u);
  } finally {
    await fleet.stop();
  }
});

test("Top Functions opens a sandwich that filters stacks and finds the function in the flamegraph", async ({
  page,
  auth,
}) => {
  const fleet = await recordingFleet(page, auth);
  try {
    await openFleet(page, auth.origin, fleet.org, fleet.hostname);
    await page.getByRole("tab", { name: "Top Functions" }).click();
    await page.getByRole("row", { name: /hot_function/u }).dblclick();
    const sandwich = page.getByRole("region", { name: "Callers and callees of hot_function" });
    await expect(sandwich).toBeVisible();
    await expect(
      sandwich.getByRole("application", { name: "Callers of hot_function" }),
    ).toBeVisible();
    expect(params(page).get("fx")).toBe("hot_function");

    await sandwich.getByRole("button", { name: "Filter stacks" }).click();
    await expect(page).toHaveURL(/[?&]fn=hot_function(&|$)/u);
    await expect(
      bar(page).getByRole("button", { name: "Remove filter fn=hot_function" }),
    ).toBeVisible();
    // The answer comes back for the new scope, and the sandwich with it.
    await expect(sandwich.getByRole("button", { name: "Clear stack filter" })).toBeVisible({
      timeout: 30_000,
    });

    await sandwich.getByRole("button", { name: "Show in Flamegraph" }).click();
    await expect(page.getByRole("tab", { name: "Flamegraph" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(page.getByLabel("Search frames").first()).toHaveValue("hot_function");
    expect(params(page).get("fg")).toMatch(/hot_function$/u);
    await expect(page.getByText(/^[1-9][\d.]*% of samples match$/u)).toBeVisible();
  } finally {
    await fleet.stop();
  }
});

test("Compare shows the change against the baseline", async ({ page, auth }) => {
  const fleet = await recordingFleet(page, auth);
  try {
    await openFleet(page, auth.origin, fleet.org, fleet.hostname);
    await bar(page).getByLabel("Compare").selectOption({ label: "1 hour earlier" });
    await expect(page).toHaveURL(/[?&]cmp=shift-1h(&|$)/u);
    await page.getByRole("tab", { name: "Top Functions" }).click();
    await expect(page.getByRole("columnheader", { name: "Change" })).toBeVisible({
      timeout: 30_000,
    });
    // An hour ago this program did not run, so its whole share is new.
    await expect(page.getByRole("row", { name: /hot_function/u })).toContainText(
      /\+[1-9][\d.]* pts$/u,
    );
    await page.getByRole("tab", { name: "Breakdown" }).click();
    await expect(page.getByRole("list", { name: "Time by service.version" })).toContainText("pts");
  } finally {
    await fleet.stop();
  }
});

test("a rearranged workspace opens the same in a second browser from its link", async ({
  page,
  auth,
  browser,
}) => {
  const fleet = await recordingFleet(page, auth);
  try {
    await openFleet(page, auth.origin, fleet.org, fleet.hostname);
    // Breakdown moves out of By Machine's group to the right edge of the flamegraph.
    const flame = page.getByRole("tabpanel", { name: "Flamegraph" });
    const box = await flame.boundingBox();
    if (!box) {
      throw new Error("the flamegraph pane has no box");
    }
    await page.getByRole("tab", { name: "Breakdown" }).dragTo(flame, {
      targetPosition: { x: box.width - 4, y: box.height / 2 },
    });
    await expect(page.getByRole("tabpanel", { name: "Breakdown" })).toBeVisible();
    await page.getByRole("tab", { name: "Call Tree" }).click();
    await page.getByLabel("Bottom-up").check();
    await expect(page).toHaveURL(/[?&]tree=bottom(&|$)/u);
    await expect(page.getByRole("treeitem").first()).toContainText("hot_function", {
      timeout: 30_000,
    });
    const layout = params(page).get("layout");
    expect(layout).toMatch(/b/u);

    const snapshot = async (each: Page) => ({
      tabs: await each
        .getByRole("tab", { selected: true })
        .evaluateAll((tabs) => tabs.map((tab) => tab.textContent).toSorted()),
      panes: await each.getByRole("tabpanel").evaluateAll((panes) =>
        panes
          .filter((pane) => !(pane as HTMLElement).hidden)
          .map((pane) => {
            const rect = pane.getBoundingClientRect();
            return `${(pane as HTMLElement).dataset.pane} ${Math.round(rect.x)},${Math.round(rect.y)} ${Math.round(rect.width)}x${Math.round(rect.height)}`;
          })
          .toSorted(),
      ),
      bottomUp: await each.getByLabel("Bottom-up").isChecked(),
    });
    const before = await snapshot(page);

    const other = await browser.newContext({ storageState: await page.context().storageState() });
    try {
      const second = await other.newPage();
      await second.setViewportSize(VIEWPORTS.desktop);
      await second.goto(page.url());
      await expect(second.getByRole("treeitem").first()).toContainText("hot_function", {
        timeout: 30_000,
      });
      expect(await snapshot(second)).toStrictEqual(before);
      expect(new URL(second.url()).searchParams.get("layout")).toBe(layout);
    } finally {
      await other.close();
    }
  } finally {
    await fleet.stop();
  }
});

test("the workspace is accessible at desktop and phone, and says filters on one dimension are ORed", async ({
  page,
  auth,
}) => {
  const fleet = await recordingFleet(page, auth);
  try {
    const either = `&filter=host.name%3A${fleet.hostname},host.name%3Aelsewhere`;
    await openFleet(page, auth.origin, fleet.org, fleet.hostname, either);
    await expect(bar(page).getByText("or", { exact: true })).toBeVisible();
    await expect(
      page.getByText(`where host.name=${fleet.hostname} or elsewhere.`, { exact: false }),
    ).toBeAttached();
    await page.getByRole("tab", { name: "Top Functions" }).click();
    await page.getByRole("row", { name: /hot_function/u }).dblclick();
    await expect(page.getByRole("region", { name: /Callers and callees/u })).toBeVisible();
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);

    // A phone folds the scope into one line, so the panes keep the screen.
    await page.setViewportSize(VIEWPORTS.phone);
    const fold = page.getByRole("button", { name: /^Scope: Last 15 minutes · 2 filters/u });
    await expect(fold).toBeVisible();
    await expect(bar(page)).toBeHidden();
    const height = (await fold.boundingBox())?.height ?? Infinity;
    expect(height).toBeLessThan(VIEWPORTS.phone.height / 10);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
    await fold.click();
    await expect(bar(page)).toBeVisible();
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
  } finally {
    await fleet.stop();
  }
});

/** The span the Over Time axis draws, in milliseconds since the epoch. */
async function axis(page: Page): Promise<{ x0: number; x1: number }> {
  const chart = page.getByRole("application", { name: "Fleet over time" });
  await expect(chart).toHaveAttribute("data-view", /^\S+ \S+$/u);
  const [x0 = 0, x1 = 0] = ((await chart.getAttribute("data-view")) ?? "").split(" ").map(Number);
  return { x0, x1 };
}

/** The axis covers the whole window, give or take the minute buckets at either end. */
async function spans(page: Page, minutes: number) {
  await expect
    .poll(async () => {
      const { x0, x1 } = await axis(page);
      return Math.round((x1 - x0) / 60_000);
    })
    .toBeGreaterThanOrEqual(minutes);
  const { x0, x1 } = await axis(page);
  expect(x1 - x0).toBeLessThanOrEqual((minutes + 2) * 60_000);
  expect(Math.abs(Date.now() - x1)).toBeLessThan(2 * 60_000);
}

test("Over Time spans the chosen window, a still window does not say Live, and a missing baseline is named", async ({
  page,
  auth,
}) => {
  const fleet = await recordingFleet(page, auth);
  // Nothing the page asks for on the way should fail, so nothing lands in the console.
  const failed: string[] = [];
  page.on("console", (message) => {
    if (message.type() === "error") {
      failed.push(message.text());
    }
  });
  try {
    await openFleet(page, auth.origin, fleet.org, fleet.hostname);
    const status = page.locator("output[data-stream]");
    await expect(status).toHaveText(/^Live/u);
    // A few minutes of samples still draw against the whole window.
    await spans(page, 15);
    await bar(page).getByLabel("Time range").selectOption({ label: "Last hour" });
    // The last hour is the default, so the URL leaves it out.
    await expect(page).not.toHaveURL(/range=/u);
    await spans(page, 60);

    // One version only, so there is nothing earlier to compare against.
    await bar(page).getByLabel("Compare").selectOption({ label: "Previous version" });
    await expect(bar(page).getByRole("status")).toHaveText(
      "No earlier version in this window to compare against",
    );

    await page.goto(`${auth.origin}/app/profiler/live?org=${fleet.org}&range=1h&refresh=off`);
    await expect(
      machines(page).getByRole("button", { name: new RegExp(fleet.hostname, "u") }),
    ).toBeVisible({ timeout: 30_000 });
    await expect(status).toHaveText("Not refreshing");
    await page.goto(`${auth.origin}/app?owner=${fleet.org}`);
    await expect(page.getByRole("region", { name: "Fleet" })).toContainText("1 machine online");
    expect(failed).toStrictEqual([]);
  } finally {
    await fleet.stop();
  }
});
