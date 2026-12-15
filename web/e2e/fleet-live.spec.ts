import { expect, signedIn, test } from "./accounts";
import { recordingFleet } from "./fleet";
import { orgByApi, projectByApi } from "./orgs";
import { skipServices, unique } from "./support";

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
    await page.goto(`${auth.origin}/app/dashboards/live?org=${fleet.org}`);
    const functions = page.getByRole("region", { name: "Self CPU" });
    await expect(functions.getByRole("alert")).toBeVisible();

    fail = false;
    const live = page.getByLabel(/Live ·/u);
    await live.check();
    const box = functions.getByRole("listbox");
    await expect(box).toBeVisible({ timeout: 30000 });
    await live.uncheck();
    await expect(functions.getByRole("alert")).toHaveCount(0);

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
    const service = page.getByLabel("Service", { exact: true });
    await service.fill("missing");
    await service.press("Enter");
    await expect(cpu).toContainText("No data in this selection");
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
  await page
    .getByRole("combobox", { name: "Project", exact: true })
    .selectOption({ label: "checkout" });
  await page.getByLabel("Service", { exact: true }).fill("shop");
  await page.getByLabel("Environment", { exact: true }).fill("prod");
  const sql = page.waitForResponse(
    (r) =>
      r.url().endsWith("/api/query/sql") && !!r.request().postData()?.includes('"service":"shop"'),
  );
  await page.getByRole("button", { name: "Apply" }).click();
  const result = await sql;
  expect(result.request().postDataJSON()).toMatchObject({
    org: String(org),
    project,
    service: "shop",
    environment: "prod",
  });
  expect(result.ok(), await result.text()).toBe(true);
  await expect(page.getByRole("region", { name: "Requests per minute" })).toContainText(
    "No data in this selection",
  );
});
