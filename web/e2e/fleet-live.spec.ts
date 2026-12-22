import { expect, signedIn, test } from "./accounts";
import { recordingFleet } from "./fleet";
import { orgByApi, projectByApi } from "./orgs";
import { refreshDashboard, skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

// A real agent needs a few seconds to record, post, and be ingested.
test.describe.configure({ timeout: 60_000 });

test("a live dashboard recovers from a failed read, drills into CPU, and filters by scope", async ({
  page,
  auth,
}) => {
  const fleet = await recordingFleet(page, auth);
  try {
    let fail = true;
    await page
      .context()
      .route("**/api/query/flame", (route) =>
        fail
          ? route.fulfill({ status: 500, json: { error: "temporarily unavailable" } })
          : route.continue(),
      );
    await page.goto(`${auth.origin}/app/dashboards/live?org=${fleet.org}&range=5m`);
    const functions = page.getByRole("region", { name: "Self CPU" });
    await expect(functions.getByRole("alert")).toBeVisible();

    fail = false;
    await functions.getByRole("button", { name: "Retry" }).click();
    const box = functions.getByRole("listbox");
    await expect(box).toBeVisible({ timeout: 30000 });
    await expect(functions.getByRole("alert")).toHaveCount(0);
    // Pausing leaves only the reads this test asks for.
    await page.getByRole("button", { name: "Live", exact: true }).click();
    await expect(page.getByRole("button", { name: /^Paused/u })).toBeVisible();
    await expect(functions).toHaveAttribute("aria-busy", "false");

    const geometry = () =>
      box.evaluate((chart) => {
        const content = chart.closest("[data-panel]")?.firstElementChild;
        if (!content) throw new Error("Missing panel content");
        return {
          top: chart.getBoundingClientRect().top,
          overflow: content.scrollHeight - content.clientHeight,
        };
      });
    const before = await geometry();
    const previous = await box.elementHandle();
    let release: () => void = () => {};
    const held = new Promise<void>((done) => {
      release = done;
    });
    await page.route(
      "**/api/query/flame",
      async (route) => {
        await held;
        await route.continue();
      },
      { times: 1 },
    );
    try {
      await refreshDashboard(page);
      await expect(functions).toHaveAttribute("aria-busy", "true");
      expect(await geometry()).toEqual(before);
    } finally {
      release();
    }
    await expect(functions).toHaveAttribute("aria-busy", "false");
    await previous.waitForElementState("hidden");
    expect(await geometry()).toEqual(before);

    await box.press("Home");
    await expect(box.getByRole("option")).toContainText("hot_function");
    await box.press("Enter");
    const detail = page.getByRole("region", { name: "Profile details" });
    await expect(detail.getByRole("list", { name: "Selected stack" })).toContainText(
      "hot_function",
    );

    const compare = page.waitForRequest(
      (r) => r.url().endsWith("/api/query/flame") && !!r.postData()?.includes("offset_secs"),
    );
    await detail.getByLabel("Compare with one hour earlier").check();
    expect((await compare).postData()).toContain("3600");

    const cpu = page.getByRole("region", { name: "Inclusive CPU" });
    await page.getByRole("button", { name: "Service All" }).click();
    const service = page.getByLabel("Find Service");
    await service.fill("missing");
    await service.press("Enter");
    await expect(cpu).toContainText("No data in this selection");
    await page.getByRole("button", { name: "Service missing" }).click();
    await service.clear();
    await service.press("Enter");
    await expect(cpu.getByRole("listbox")).toBeVisible();
  } finally {
    await fleet.stop();
  }
});

test("the service health starter applies the selected project to its SQL panels", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Health "));
  const project = await projectByApi(page, auth, org, "checkout");
  await page.goto(`${auth.origin}/app/dashboards/service-health?org=${org}`);
  const controls = page.getByRole("group", { name: "Dashboard controls" });
  await expect(controls).toBeVisible();
  const main = page.getByRole("main");
  const top = await main.evaluate((el) => {
    el.scrollTop = 250;
    return el.getBoundingClientRect().top;
  });
  expect(await controls.evaluate((el) => el.getBoundingClientRect().top)).toBe(top);
  await page.getByRole("button", { name: "Project All" }).click();
  await page.getByRole("button", { name: "checkout", exact: true }).click();
  await page.getByRole("button", { name: "Environment All" }).click();
  await page.getByLabel("Find Environment").fill("prod");
  await page.getByLabel("Find Environment").press("Enter");
  await page.getByRole("button", { name: "Service All" }).click();
  await page.getByLabel("Find Service").fill("shop");
  const sql = page.waitForResponse(
    (r) =>
      r.url().endsWith("/api/query/sql") && !!r.request().postData()?.includes('"service":"shop"'),
  );
  await page.getByLabel("Find Service").press("Enter");
  const result = await sql;
  expect(result.request().postDataJSON()).toMatchObject({
    org: String(org),
    project,
    service: "shop",
    environment: "prod",
  });
  expect(result.ok(), await result.text()).toBe(true);
  await expect(page.getByRole("region", { name: "Request explorer" })).toContainText(
    "No data in this selection",
  );
  await page.getByRole("button", { name: "Last hour" }).click();
  await page.getByRole("option", { name: "Last 15 min" }).click();
  await expect(page).toHaveURL(/range=15m/u);
  await page.reload();
  await expect(page.getByRole("button", { name: "Service shop" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Environment prod" })).toBeVisible();
  await page.getByRole("button", { name: "Earlier" }).click();
  await expect(page).toHaveURL(/range=\d+-\d+/u);
  await page.goBack();
  await expect(page.getByRole("button", { name: "Last 15 min" })).toBeVisible();
  await page.goForward();
  await expect(page.getByRole("button", { name: "Go live" })).toBeVisible();
});
