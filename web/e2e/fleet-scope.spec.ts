import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { recordingFleet } from "./fleet";
import { orgByApi } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

// A real agent needs a few seconds to record, post, and be ingested.
test.describe.configure({ timeout: 90_000 });

const bar = (page: Page) => page.getByRole("group", { name: "Fleet scope" });
const chips = (page: Page) => bar(page).getByRole("button", { name: /^Filter /u });
const flame = (page: Page) => page.getByRole("application", { name: "Fleet flamegraph" });

/**
 * Adds a filter through the + Filter popover. Unless told otherwise, the value must be one
 * services offered for the dimension, which is how the picker shows what is there to slice by.
 */
async function addFilter(page: Page, dimension: string, value: string, offered = true) {
  await bar(page).getByRole("button", { name: "+ Filter" }).click();
  const popover = page.getByRole("dialog", { name: "Add a filter" });
  // New data reaches the picker within a minute's reload; usually it is there already.
  await expect(async () => {
    await popover.getByLabel("Dimension").selectOption(dimension, { timeout: 1_000 });
  }).toPass({ timeout: 20_000 });
  if (offered) {
    await expect(popover.locator(`datalist option[value="${value}"]`)).toBeAttached();
  }
  // Exact, since "Suggested values" holds the picker's quick choices.
  await popover.getByLabel(dimension === "fn:" ? "Function" : "Value", { exact: true }).fill(value);
  await popover.getByRole("button", { name: "Add" }).click();
  await expect(popover).toBeHidden();
}

/** Waits for the flamegraph to hold the recorded program's hot function. */
async function seesHotFunction(page: Page) {
  await expect(flame(page)).toBeVisible({ timeout: 30_000 });
  await page.getByLabel("Search frames").fill("hot_function");
  await expect(page.getByText(/^[1-9][\d.]*% of samples match$/u)).toBeVisible();
}

const scopeOf = (page: Page) => new URL(page.url()).searchParams;

/** On a phone the scope bar folds into one button; this opens it. */
async function unfold(page: Page) {
  const fold = page.getByRole("button", { expanded: false, name: /^Scope: /u });
  await expect(bar(page)).toBeHidden();
  await fold.click();
  await expect(bar(page)).toBeVisible();
}

test("slicing across dimensions lands in the URL, and Back and Forward restore each scope", async ({
  page,
  auth,
}) => {
  const fleet = await recordingFleet(page, auth);
  try {
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${auth.origin}/app/profiler/live?org=${fleet.org}&range=15m&refresh=5s`);
    await seesHotFunction(page);

    const steps: { url: string; chips: string[]; compare: string }[] = [];
    const remember = async () => {
      steps.push({
        url: page.url(),
        chips: await chips(page).allTextContents(),
        compare: await bar(page).getByLabel("Compare").inputValue(),
      });
    };
    await remember();

    await addFilter(page, "service.name", "hot-calls");
    await expect(chips(page)).toHaveText(["service.name=hot-calls"]);
    await remember();
    await addFilter(page, "deployment.environment", "prod");
    await remember();
    await addFilter(page, "host.name", fleet.hostname);
    await remember();
    // Every slice still holds the program, so the filters reached services as dimensions.
    await seesHotFunction(page);
    expect(scopeOf(page).get("filter")).toBe(
      `service.name:hot-calls,deployment.environment:prod,host.name:${fleet.hostname}`,
    );

    await addFilter(page, "fn:", "hot_function", false);
    await expect(
      bar(page).getByRole("button", { name: "Filter fn=hot_function", exact: true }),
    ).toBeVisible();
    expect(scopeOf(page).get("fn")).toBe("hot_function");
    await seesHotFunction(page);
    await remember();

    await bar(page).getByLabel("Compare").selectOption({ label: "1 day earlier" });
    expect(scopeOf(page).get("cmp")).toBe("shift-1d");
    await remember();

    await bar(page).getByLabel("Compare").selectOption({ label: "Custom baseline" });
    expect(scopeOf(page).get("cmp")).toBe("custom");
    await remember();
    const baseline = page.getByRole("group", { name: "Baseline" });
    await baseline.getByLabel("Baseline window").selectOption({ label: "Last day" });
    expect(scopeOf(page).get("baseRange")).toBe("1d");
    await remember();

    // A slice no data matches says so instead of drawing nothing. Values of one dimension are
    // either-or, so the real host goes first.
    await bar(page)
      .getByRole("button", { name: `Remove filter host.name=${fleet.hostname}` })
      .click();
    await expect(chips(page)).toHaveCount(3);
    await remember();
    await addFilter(page, "host.name", "nowhere", false);
    await expect(page.locator("[data-empty-window]").first()).toBeVisible({ timeout: 20_000 });

    // Back from the empty slice, then through every scope before it, then Forward again.
    for (const step of steps.toReversed()) {
      await page.goBack();
      await expect(page).toHaveURL(step.url);
      await expect(chips(page)).toHaveText(step.chips);
      await expect(bar(page).getByLabel("Compare")).toHaveValue(step.compare);
    }
    for (const step of steps.slice(1)) {
      await page.goForward();
      await expect(page).toHaveURL(step.url);
      await expect(chips(page)).toHaveText(step.chips);
      await expect(bar(page).getByLabel("Compare")).toHaveValue(step.compare);
    }
    await expectAccessible(page);
  } finally {
    await fleet.stop();
  }
});

test("brushing Over Time narrows the window, and Back widens it again", async ({ page, auth }) => {
  const fleet = await recordingFleet(page, auth);
  try {
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${auth.origin}/app/profiler/live?org=${fleet.org}&range=15m&refresh=5s`);
    const chart = page.getByRole("application", { name: "Fleet over time" });
    await expect(chart).toBeVisible({ timeout: 30_000 });
    const box = await chart.boundingBox();
    if (!box) {
      throw new Error("the chart has no box");
    }
    const y = box.y + box.height / 2;
    await page.mouse.move(box.x + box.width * 0.55, y);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width * 0.75, y, { steps: 5 });
    await page.mouse.up();

    await expect(page).toHaveURL(/[?&]range=\d+-\d+(&|$)/u);
    const [start, end] = (scopeOf(page).get("range") ?? "").split("-").map(Number);
    expect(end ?? 0).toBeGreaterThan(start ?? 0);
    // Under a quarter of 15 minutes, and recent.
    expect((end ?? 0) - (start ?? 0)).toBeLessThan(15 * 60_000 * 0.3);
    expect(Date.now() - (end ?? 0)).toBeLessThan(15 * 60_000);
    await expect(bar(page).getByLabel("Time range").locator("option:checked")).toHaveText(
      / UTC to .* UTC$/u,
    );

    await page.goBack();
    await expect(page).toHaveURL(/[?&]range=15m(&|$)/u);
    await expect(bar(page).getByLabel("Time range")).toHaveValue("900");
  } finally {
    await fleet.stop();
  }
});

test("an empty time window says so and offers a way back", async ({ page, auth }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Empty "));
  // A June 2001 hour, long before any agent recorded anything.
  const range = "991353600000-991357200000";
  await page.goto(
    `${auth.origin}/app/profiler/live?org=${org}&range=${range}&filter=host.name:nowhere`,
  );
  // Over Time, By Machine, and Flamegraph are the panes on screen.
  const empty = page.locator("[data-empty-window]:visible");
  await expect(empty).toHaveCount(3);
  await expect(empty.first()).toContainText("No samples in this window");
  await expect(empty.first()).toContainText(
    "Nothing was recorded in 2001-06-01 00:00:00 UTC to 2001-06-01 01:00:00 UTC where host.name=nowhere.",
  );
  await expectAccessible(page);

  // The long window label still fits a phone, folded and open.
  await page.setViewportSize(VIEWPORTS.phone);
  await expectNoHorizontalOverflow(page);
  await unfold(page);
  await expectNoHorizontalOverflow(page);
  const picker = await bar(page).getByLabel("Time range").boundingBox();
  expect((picker?.x ?? 0) + (picker?.width ?? Infinity)).toBeLessThanOrEqual(VIEWPORTS.phone.width);
  await page.setViewportSize(VIEWPORTS.desktop);

  await empty.first().getByRole("button", { name: "Clear filters" }).click();
  await expect(page).not.toHaveURL(/filter=/u);
  await page
    .locator("[data-empty-window]")
    .first()
    .getByRole("button", { name: "Show the last hour" })
    .click();
  await expect(page).toHaveURL(`${auth.origin}/app/profiler/live?org=${org}`);
  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`range=${range}`, "u"));
});

test("the scope bar works from the keyboard and fits a phone", async ({ page, auth }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Keys "));
  await page.setViewportSize(VIEWPORTS.phone);
  // A shared window that is not a preset still shows in the picker.
  await page.goto(`${auth.origin}/app/profiler/live?org=${org}&range=30m`);
  await unfold(page);
  await expect(bar(page).getByLabel("Time range")).toHaveValue("1800");
  await expect(bar(page).getByLabel("Time range").locator("option:checked")).toHaveText("Last 30m");

  const add = bar(page).getByRole("button", { name: "+ Filter" });
  await add.focus();
  await page.keyboard.press("Enter");
  const popover = page.getByRole("dialog", { name: "Add a filter" });
  await expect(popover.getByLabel("Dimension")).toBeFocused();
  await popover.getByLabel("Dimension").selectOption("fn:");
  await page.keyboard.press("Tab");
  await expect(popover.getByLabel("Function")).toBeFocused();
  await page.keyboard.type("parse_json");
  await page.keyboard.press("Enter");
  await expect(popover).toBeHidden();
  await expect(add).toBeFocused();
  expect(scopeOf(page).get("fn")).toBe("parse_json");
  await expect(page.getByText("Showing Last 30m where stacks through parse_json.")).toBeAttached();

  await expectNoHorizontalOverflow(page);
  await expectAccessible(page);

  const remove = bar(page).getByRole("button", { name: "Remove filter fn=parse_json" });
  await remove.focus();
  await page.keyboard.press("Enter");
  await expect(remove).toHaveCount(0);
  await expect(add).toBeFocused();
  expect(scopeOf(page).get("fn")).toBeNull();
});
