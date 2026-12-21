import { expect, signedIn, test } from "./accounts";
import { fleetOfOne } from "./agents";
import { expectAccessible, skipServices } from "./support";

test.skip(skipServices, "Search needs services");

test("Ctrl+N and Ctrl+P cycle results without changing the query", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app`);
  await page.keyboard.press("Control+k");
  const dialog = page.getByRole("dialog");
  const box = dialog.getByRole("combobox");
  const options = dialog.getByRole("option");
  await box.fill(">");
  await box.press("Control+p");
  await expect(options.last()).toHaveAttribute("aria-selected", "true");
  await box.press("Control+n");
  await expect(options.first()).toHaveAttribute("aria-selected", "true");
  await box.press("Control+n");
  await expect(options.nth(1)).toHaveAttribute("aria-selected", "true");
  await expect(box).toHaveValue(">");
  await expect(box).toBeFocused();
});

test("Left and Right wrap within Browse and otherwise move the caret", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app`);
  await page.keyboard.press("Control+k");
  const dialog = page.getByRole("dialog");
  const box = dialog.getByRole("combobox");
  const selected = dialog.getByRole("option", { selected: true });
  await box.press("ArrowUp");
  await expect(selected).toContainText("Projects");
  await box.press("ArrowRight");
  await expect(selected).toContainText("Dashboards");
  await box.press("ArrowLeft");
  await expect(selected).toContainText("Projects");
  await box.press("ArrowLeft");
  await expect(selected).toContainText("Machines");
  await box.press("ArrowUp");
  await expect(selected).toContainText("Captures");
  await box.press("Enter");
  await expect(box).toHaveValue("capture:");
  await box.press("ArrowLeft");
  await expect(box).toHaveJSProperty("selectionStart", 7);
  await box.press("ArrowRight");
  await expect(box).toHaveJSProperty("selectionStart", 8);
});

test("late telemetry preserves keyboard selection and SQL stays local", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app`);
  const requests: string[] = [];
  let release = () => {};
  const delayed = new Promise<void>((resolve) => {
    release = resolve;
  });
  await page.route("**/api/search**", async (route) => {
    const { q } = route.request().postDataJSON();
    requests.push(q);
    if (route.request().url().endsWith("telemetry")) {
      await delayed;
      await route.fulfill({
        json: {
          results: [
            {
              kind: "service",
              name: q,
              id: "7",
              org: 1,
              org_name: "Personal",
              personal: true,
              detail: "Last hour",
            },
          ],
        },
      });
    } else await route.fulfill({ status: 503 });
  });
  await page.keyboard.press("Control+k");
  const dialog = page.getByRole("dialog");
  const box = dialog.getByRole("combobox");
  await box.fill("dash");
  await expect(dialog.getByText("Resources unavailable")).toBeVisible();
  await box.press("ArrowDown");
  const selected = dialog.getByRole("option", { selected: true });
  const before = await selected.innerText();
  release();
  await expect(dialog.getByRole("option").first()).toContainText("Last hour");
  await expect(selected).toHaveText(before, { useInnerText: true });
  await box.fill("sql:trace_id");
  await expect(dialog.getByRole("option").filter({ hasText: "spans.trace_id" })).toBeVisible();
  await box.fill(">api key");
  await expect(dialog.getByRole("option").first()).toContainText("Enrollment keys");
  await expectAccessible(page);
  expect(requests).toEqual(["dash", "dash"]);
});

test("changing a search cancels the old lookup and a personal trace opens in Service health", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app`);
  const trace = "abcdef0123456789abcdef0123456789";
  const path = "**/api/search/telemetry";
  const canceled = page.waitForEvent(
    "requestfailed",
    (request) =>
      request.url().endsWith("/api/search/telemetry") && request.postDataJSON().q === "old",
  );
  await page.route(path, async (route) => {
    if (route.request().postDataJSON().q === "old") await canceled;
    await route.fulfill({
      json: {
        results: [
          {
            kind: "trace",
            name: trace,
            id: trace,
            org: 72,
            org_name: "Personal",
            personal: true,
            detail: "Last hour",
          },
        ],
      },
    });
  });
  await page.keyboard.press("Control+k");
  const box = page.getByRole("dialog").getByRole("combobox");
  const started = page.waitForRequest(path);
  await box.fill("trace:old");
  await started;
  await box.fill("trace:abcdef");
  await canceled;
  await expect(page.getByRole("option").filter({ hasText: trace })).toBeVisible();
  await box.press("Enter");
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/service-health?trace=${trace}`);
  const breadcrumb = page.getByRole("navigation", { name: "Breadcrumb" });
  await expect(breadcrumb).toContainText(`Trace ${trace.slice(0, 8)}`);
  await page.getByRole("button", { name: /Back to requests/u }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/service-health`);
  await expect(breadcrumb).not.toContainText(`Trace ${trace.slice(0, 8)}`);
});

test("search opens a machine across organizations, then runs a machine action", async ({
  page,
  auth,
}) => {
  const { agent, machine, org, node } = await fleetOfOne(page, auth);
  try {
    await page.goto(`${auth.origin}/app?owner=0`);
    await page.keyboard.press("Control+k");
    const box = page.getByRole("combobox", { name: "Search commands" });
    await expect(box).toBeFocused();
    await page.getByRole("button", { name: "Search tips" }).click();
    await page.getByRole("option").filter({ hasText: "Find a host" }).click();
    await expect(box).toHaveValue("machine:");
    await expect(box).toBeFocused();
    await box.fill(`machine:${node} env:prod org:Personal`);
    await expect(page.getByText(/No results/u)).toBeVisible();
    await box.fill(`org:fleet machine:${node} env:prod tag:cluster=lab-1`);
    const option = page.getByRole("dialog").getByRole("option");
    await expect(option).toHaveCount(1);
    await expect(option).toContainText("Fleet ");
    await expectAccessible(page);
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL(`${auth.origin}/app/machines/${machine.id}`);
    await expect(page.getByRole("link", { name: "Explore live data" })).toBeVisible();
    await page.keyboard.press("Meta+k");
    await box.fill(">copy hostname");
    await expect(option.first()).toContainText(/Copy hostname/iu);
    await box.fill(">host");
    await expect(option.filter({ hasText: "Machines" })).toHaveCount(1);
    await box.fill(">explore this machine");
    await page.keyboard.press("Enter");
    await expect(box).toBeHidden();
    await expect(page).toHaveURL(
      `${auth.origin}/app/dashboards/live?machine=${machine.id}&org=${org}`,
    );
  } finally {
    await agent.stop();
  }
});
