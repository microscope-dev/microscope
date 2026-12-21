import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { recordingFleet } from "./fleet";
import { orgByApi } from "./orgs";
import { skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

async function saveDashboard(page: Page, name: string): Promise<string> {
  await page.getByRole("button", { name: "More actions" }).click();
  await page.getByRole("menuitem", { name: "Duplicate dashboard" }).click();
  const dialog = page.getByRole("dialog", { name: "Save as a dashboard" });
  await dialog.getByLabel("Name").fill(name);
  await dialog.getByRole("button", { name: "Save dashboard" }).click();
  await expect(page).toHaveURL(/\/app\/dashboards\/\d+(?:\?org=\d+)?$/u);
  await expect(page.locator("h1")).toContainText(name);
  return /dashboards\/(\d+)/u.exec(page.url())?.[1] ?? "";
}

async function openLive(page: Page, app: AuthApp, org: number) {
  await page.goto(`${app.origin}/app/dashboards/live?org=${org}`);
  await expect(page.getByRole("button", { name: "Service All" })).toBeVisible();
}

async function saveSession(page: Page) {
  await page.getByRole("button", { name: "Save investigation" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Save investigation" }).click();
}

async function changePanelTitle(page: Page, title: string) {
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await page.getByRole("button", { name: "Manage panels" }).click();
  const editor = page.getByRole("dialog", { name: "Edit dashboard" });
  await editor
    .getByRole("group", { name: "Inclusive CPU" })
    .getByRole("button", { name: "Edit panel" })
    .click();
  await editor.getByLabel("Panel title").fill(title);
  await editor.getByRole("button", { name: "Apply" }).click();
  await editor.getByRole("button", { name: "Apply layout" }).click();
}

test("Save as shows a fixed audience only when scoped to one project", async ({ page, auth }) => {
  await signedIn(page, auth);
  const name = unique("Payments ");
  const project = await page.request.post(`${auth.origin}/api/projects`, { data: { name } });
  expect(project.ok()).toBe(true);
  const dialog = page.getByRole("dialog", { name: "Save as a dashboard" });
  const audience = dialog.getByRole("combobox", { name: "Visible to" });
  const label = `People with access to ${name}`;
  await page.goto(`${auth.origin}/app/dashboards/service-health`);
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await page.getByRole("button", { name: "Save as copy" }).click();
  await expect(dialog.getByLabel("Dashboard name")).toBeFocused();
  await audience.selectOption({ label });
  await dialog.getByRole("button", { name: "Save dashboard" }).click();
  await expect(page).toHaveURL(/\/app\/dashboards\/\d+$/u);
  await page.getByRole("button", { name: "More actions" }).click();
  await page.getByRole("menuitem", { name: "Duplicate dashboard" }).click();
  await expect(dialog.getByText(label)).toBeVisible();
  await expect(audience).toHaveCount(0);
});

test("panel gestures preview, cancel and persist only on save", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(`${auth.origin}/app/dashboards/service-health`);
  const name = unique("Layout ");
  await saveDashboard(page, name);
  const edit = page.getByRole("button", { name: "Edit", exact: true });
  const move = page.getByRole("button", { name: "Move panel: Recent failures" });
  const resize = page.getByRole("button", { name: "Resize panel: Recent failures" });
  const requests = page.getByRole("region", { name: "Recent failures" });
  const first = page.locator("[data-panel]").nth(1);
  await expect(move).toHaveCount(0);
  await edit.click();
  await resize.scrollIntoViewIfNeeded();
  const originalHeight = await requests.evaluate((el) => el.clientHeight);
  const corner = await resize.boundingBox();
  if (!corner) throw new Error("Missing resize handle");
  for (const cancel of [true, false]) {
    await resize.hover();
    await page.mouse.down();
    await page.mouse.move(corner.x + 16 - 100, corner.y + 16 + 48, { steps: 5 });
    await expect.poll(() => requests.evaluate((el) => el.clientHeight)).toBe(originalHeight + 48);
    if (cancel) await page.keyboard.press("Escape");
    await page.mouse.up();
    if (cancel)
      await expect.poll(() => requests.evaluate((el) => el.clientHeight)).toBe(originalHeight);
  }
  await move.dragTo(page.getByRole("region", { name: "Recent logs" }));
  await expect(first).toHaveAttribute("aria-label", "Recent logs");
  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(edit).toBeVisible();
  await page.reload();
  await expect(first).toHaveAttribute("aria-label", "Recent logs");
  await expect(resize).toHaveCount(0);
  await expect(requests).toHaveCSS("grid-column-start", "span 5");
  expect(await requests.evaluate((el) => el.clientHeight)).toBe(originalHeight + 48);
  await edit.click();
  await move.press("ArrowLeft");
  await expect(first).toHaveAttribute("aria-label", "Recent failures");
  await resize.press("ArrowRight");
  await expect(resize).toBeFocused();
  await expect(requests).toHaveCSS("grid-column-start", "span 6");
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(first).toHaveAttribute("aria-label", "Recent logs");
  await expect(requests).toHaveCSS("grid-column-start", "span 5");
});

test("changing the time window keeps preset edits until Cancel", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/dashboards/live`);
  await changePanelTitle(page, "Working draft");
  await page.getByRole("button", { name: "Previous window" }).click();
  await expect(page).toHaveURL(/range=\d+-\d+/u);
  await expect(page.getByRole("region", { name: "Working draft" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Save as copy" })).toBeVisible();
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(page.getByRole("region", { name: "Inclusive CPU" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Edit panel: Inclusive CPU" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Save investigation" })).toBeVisible();
});

test("investigation breadcrumbs clear filters while Back restores them", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/dashboards/live`);
  await saveSession(page);
  await expect(page).toHaveURL(/\/sessions\/\d+$/u);
  const detail = page.url();
  const title = `Investigation ${detail.split("/").at(-1)}`;
  const trail = page.getByRole("navigation", { name: "Breadcrumb" });
  const parent = trail.getByRole("link", { name: "Investigations" });
  const list = `${auth.origin}/app/dashboards/sessions`;
  await parent.click();
  await expect(page).toHaveURL(list);
  await expect(page.getByRole("link", { name: title })).toBeVisible();
  await expect(page.getByRole("combobox", { name: "Organization" })).toHaveCount(0);

  const team = await orgByApi(page, auth, unique("Team "));
  await page.goto(detail);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(title);
  await parent.click();
  await expect(page).toHaveURL(list);
  const owner = page.getByRole("combobox", { name: "Organization" });
  await expect(owner).toHaveValue("-1");
  await owner.selectOption("0");
  await owner.selectOption(String(team));
  await expect(page.getByText(/No investigations yet/u)).toBeVisible();
  await page.goBack();
  await expect(owner).toHaveValue("0");
  await page.getByRole("link", { name: title }).click();
  await expect(page).toHaveURL(detail);
  await page.goBack();
  await expect(page).toHaveURL(`${list}?owner=0`);
  await expect(owner).toHaveValue("0");
  await page.goForward();
  await parent.click();
  await expect(page).toHaveURL(list);
  await expect(owner).toHaveValue("-1");
  await page.goto(`${auth.origin}/app/dashboards/sessions?owner=999999999`);
  await expect(page.getByText("You are not in this organization")).toBeVisible();
  await expect(page.getByRole("link", { name: title })).toHaveCount(0);
  await page.goto(`${auth.origin}/app/dashboards/live?org=999999999`);
  await expect(page.getByText("This organization is unavailable.")).toBeVisible();
});

test("dashboard breadcrumbs show all organizations while deletion returns to Personal", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  await orgByApi(page, auth, unique("Team "));
  await page.goto(`${auth.origin}/app/dashboards/live`);
  const name = unique("Personal ");
  const id = await saveDashboard(page, name);
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/${id}`);
  await page.reload();
  await page
    .getByRole("navigation", { name: "Breadcrumb" })
    .getByRole("link", { name: "Dashboards" })
    .click();
  const list = `${auth.origin}/app/dashboards`;
  await expect(page).toHaveURL(list);
  await expect(page.getByRole("combobox", { name: "Organization" })).toHaveValue("-1");
  await page.getByRole("list", { name: "Dashboards" }).getByRole("link", { name }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/${id}`);
  const copy = await saveDashboard(page, unique("Copy "));
  expect(copy).not.toBe(id);
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/${copy}`);
  await page.getByRole("button", { name: "More actions" }).click();
  await page.getByRole("menuitem", { name: "Delete dashboard…" }).click();
  await page
    .getByRole("dialog", { name: "Delete dashboard" })
    .getByRole("button", { name: "Delete dashboard" })
    .click();
  await expect(page).toHaveURL(`${list}?owner=0`);
  await expect(page.getByRole("list", { name: "Dashboards" }).getByRole("link")).toHaveText([
    new RegExp(name, "u"),
  ]);
});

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
  await page.getByRole("button", { name: "Save changes" }).click();
  expect((await changed).ok()).toBe(true);
  await second.getByRole("button", { name: "Save changes" }).click();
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
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/${id}?org=${org}`);

  // A link from Recent has no org hint.
  await page.goto(`${auth.origin}/app/dashboards/${id}`);
  const trail = page.getByRole("navigation", { name: "Breadcrumb" });
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(name);
  await trail.getByRole("link", { name: "Dashboards", exact: true }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards`);
  await page.getByRole("list", { name: "Dashboards" }).getByRole("link", { name }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/${id}?org=${org}`);
  await page.reload();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(name);
  await changePanelTitle(page, "Cost by stack");
  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(page.getByText(`Saved ${name}`)).toBeVisible();
  await page.reload();
  await expect(page.getByRole("region", { name: "Cost by stack" })).toBeVisible();

  await page.getByRole("button", { name: "More actions" }).click();
  await page.getByRole("menuitem", { name: "Delete dashboard…" }).click();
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
    await page.getByRole("button", { name: "Live", exact: true }).click();
    await expect(page.getByRole("listbox").first()).toBeVisible({ timeout: 30000 });
    await saveSession(page);
    await expect(page).toHaveURL(/\/app\/dashboards\/sessions\/\d+$/u);
    const id = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";

    await page
      .locator("[data-saved=session]")
      .getByRole("button", { name: "Pin investigation" })
      .click();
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
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(name);
    await trail.getByRole("link", { name: "Investigations", exact: true }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/dashboards/sessions`);
    await page.getByRole("main").getByRole("link", { name }).click();
    await expect(page).toHaveURL(new RegExp(`/sessions/${id}$`, "u"));
    await page.locator("[data-saved=session]").getByRole("button", { name: "Unpin" }).click();
    await expect(badge).toHaveCount(0);
  } finally {
    await fleet.stop();
  }
});
