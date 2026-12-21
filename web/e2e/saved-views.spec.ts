import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { recordingFleet } from "./fleet";
import { orgByApi } from "./orgs";
import { skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

async function saveDashboard(page: Page, name: string): Promise<string> {
  await page.getByRole("button", { name: "Save as a copy…" }).click();
  const dialog = page.getByRole("dialog", { name: "Save as a dashboard" });
  await dialog.getByLabel("Name").fill(name);
  await dialog.getByRole("button", { name: "Save dashboard" }).click();
  await expect(page).toHaveURL(/\/app\/dashboards\/\d+\?org=\d+$/u);
  await expect(page.locator("h1")).toContainText(name);
  return /dashboards\/(\d+)/u.exec(page.url())?.[1] ?? "";
}

async function openLive(page: Page, app: AuthApp, org: number) {
  await page.goto(`${app.origin}/app/dashboards/live?org=${org}`);
  await expect(page.getByLabel("Service", { exact: true })).toBeVisible();
}

async function saveSession(page: Page) {
  await page.getByRole("button", { name: "Save investigation…" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Save investigation" }).click();
}

async function changePanelTitle(page: Page, title: string) {
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  const editor = page.getByRole("dialog", { name: "Edit dashboard" });
  await editor
    .getByRole("group", { name: "Inclusive CPU" })
    .getByRole("button", { name: "Edit panel" })
    .click();
  await editor.getByLabel("Panel title").fill(title);
  await editor.getByRole("button", { name: "Apply" }).click();
  await editor.getByRole("button", { name: "Save", exact: true }).click();
}

test("two tabs can compare conflicting dashboard edits before reloading", async ({
  page,
  auth,
}) => {
  test.setTimeout(30_000);
  await signedIn(page, auth);
  await openLive(page, auth, await orgByApi(page, auth, unique("Concurrent ")));
  await saveDashboard(page, unique("Draft "));
  const second = await page.context().newPage();
  await second.goto(page.url());
  await changePanelTitle(second, "My draft");
  await changePanelTitle(page, "First edit");
  const changed = page.waitForResponse(
    (r) => r.url().includes("/api/dashboards/") && r.request().method() === "PATCH",
  );
  await page.getByRole("button", { name: "Save dashboard" }).click();
  expect((await changed).ok()).toBe(true);
  await second.getByRole("button", { name: "Save dashboard" }).click();
  const conflict = second.getByRole("dialog", { name: "Dashboard changed" });
  await conflict.getByRole("button", { name: "Compare" }).click();
  await expect(conflict.getByLabel("Your draft")).toHaveValue(/My draft/u);
  await expect(conflict.getByLabel("Saved dashboard")).toHaveValue(/First edit/u);
  await conflict.getByRole("button", { name: "Reload" }).click();
  await expect(second.getByRole("region", { name: "First edit" })).toBeVisible();
});

test("a dashboard saves, reopens from Home, edits, and deletes", async ({ page, auth }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Dash "));
  await openLive(page, auth, org);

  const name = unique("Checkout ");
  const id = await saveDashboard(page, name);

  const trail = page.getByRole("navigation", { name: "Breadcrumb" });
  await expect(trail.locator('[aria-current="page"]')).toHaveText(name);
  await trail.getByRole("link", { name: "Dashboards", exact: true }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards?owner=${org}`);
  await page.getByRole("list", { name: "Dashboards" }).getByRole("link", { name }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/${id}?org=${org}`);
  await page.reload();
  await expect(trail.locator('[aria-current="page"]')).toHaveText(name);
  await changePanelTitle(page, "Cost by stack");
  await page.getByRole("button", { name: "Save dashboard" }).click();
  await expect(page.getByText(`Saved ${name}`)).toBeVisible();
  await page.reload();
  await expect(page.getByRole("region", { name: "Cost by stack" })).toBeVisible();

  await page.getByRole("button", { name: "Delete…" }).click();
  await page
    .getByRole("dialog", { name: "Delete dashboard" })
    .getByRole("button", { name: "Delete dashboard" })
    .click();
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards?owner=${org}`);
  await page.goto(`${auth.origin}/app/dashboards/${id}`);
  await expect(page.getByText("Cannot open dashboard")).toBeVisible();
});

test("pinning an investigation shows its size and it can be reopened and unpinned", async ({
  page,
  auth,
}) => {
  test.setTimeout(60_000);
  const fleet = await recordingFleet(page, auth);
  try {
    await openLive(page, auth, fleet.org);
    await page.getByLabel(/Live ·/u).check();
    await expect(page.getByRole("listbox").first()).toBeVisible({ timeout: 30000 });
    await saveSession(page);
    await expect(page).toHaveURL(/\/app\/dashboards\/sessions\/\d+$/u);
    const id = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";

    await page.locator("[data-saved=session]").getByRole("button", { name: "Pin…" }).click();
    const dialog = page.getByRole("dialog", { name: "Pin this investigation" });
    await expect(dialog.locator("[data-estimate]")).toHaveText(
      /^Pinning holds about [\d.]+ [KMG]?B from 1 machine past retention\./u,
    );
    const name = unique("Incident ");
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByRole("button", { name: /^Pin investigation \(/u }).click();
    const badge = page.locator("[data-saved=session] [data-pinned]");
    await expect(badge).toHaveText(/^Pinned · [\d.]+ [KMG]?B$/u);

    const trail = page.getByRole("navigation", { name: "Breadcrumb" });
    await expect(trail.locator('[aria-current="page"]')).toHaveText(name);
    await trail.getByRole("link", { name: "Investigations", exact: true }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/dashboards/sessions?owner=${fleet.org}`);
    await page.getByRole("main").getByRole("link", { name }).click();
    await expect(page).toHaveURL(new RegExp(`/sessions/${id}$`, "u"));
    await page.locator("[data-saved=session]").getByRole("button", { name: "Unpin" }).click();
    await expect(badge).toHaveCount(0);
  } finally {
    await fleet.stop();
  }
});
