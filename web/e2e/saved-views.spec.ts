import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { recordingFleet } from "./fleet";
import { join, orgByApi, projectByApi, someoneElse } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

async function saveDashboard(page: Page, name: string, place?: string): Promise<string> {
  await page.getByRole("button", { name: "Save as a copy…" }).click();
  const dialog = page.getByRole("dialog", { name: "Save as a dashboard" });
  await dialog.getByLabel("Name").fill(name);
  if (place) {
    await dialog.getByLabel("Who can see it").selectOption({ label: place });
  }
  await dialog.getByRole("button", { name: "Save dashboard" }).click();
  await expect(page).toHaveURL(/\/app\/dashboards\/\d+\?org=\d+$/u);
  await expect(page.locator("h1")).toContainText(name);
  return /dashboards\/(\d+)/u.exec(page.url())?.[1] ?? "";
}

async function openLive(page: Page, app: AuthApp, org: number) {
  await page.setViewportSize(VIEWPORTS.desktop);
  await page.goto(`${app.origin}/app/dashboards/live?org=${org}`);
  await expect(page.getByLabel("Service", { exact: true })).toBeVisible();
}

async function saveSession(page: Page) {
  await page.getByRole("button", { name: "Save session…" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Save session" }).click();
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
  const name = unique("Draft ");
  await saveDashboard(page, name);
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

test("a dashboard saves, reopens the same from the hub, and can be edited and deleted", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Dash "));
  await openLive(page, auth, org);

  const name = unique("Checkout ");
  const id = await saveDashboard(page, name);

  await page.goto(`${auth.origin}/app/dashboards?owner=${org}`);
  await page.getByRole("list", { name: "Dashboards" }).getByRole("link", { name }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/dashboards/${id}?org=${org}`);
  await expect(page.locator("h1")).toHaveText(name);
  await expectAccessible(page);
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
  const list = page.getByRole("list", { name: "Dashboards" });
  await expect(list).toBeVisible();
  await expect(list.getByRole("link", { name })).toHaveCount(0);
  await page.goto(`${auth.origin}/app/dashboards/${id}`);
  await expect(page.getByText("Cannot open dashboard")).toBeVisible();
});

/** Changes the URL the way Back and Forward do, without loading the page again. */
async function moveTo(page: Page, url: string) {
  await page.evaluate((next) => {
    history.pushState(null, "", next);
    dispatchEvent(new PopStateEvent("popstate"));
  }, url);
  await expect(page).toHaveURL(url);
}

test("a new dashboard is offered the projects of the org on screen, after the org changes", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  const first = await orgByApi(page, auth, unique("First "));
  const second = await orgByApi(page, auth, unique("Second "));
  await projectByApi(page, auth, first, "alpha");
  await projectByApi(page, auth, second, "beta");
  await openLive(page, auth, first);
  const dialog = page.getByRole("dialog", { name: "Save as a dashboard" });
  const places = dialog.getByLabel("Who can see it").locator("option");
  await page.getByRole("button", { name: "Save as a copy…" }).click();
  await expect(places).toContainText(["Everyone", "People with access to alpha"]);
  await dialog.getByRole("button", { name: "Cancel" }).click();

  await moveTo(page, page.url().replace(`org=${first}`, `org=${second}`));
  await page.getByRole("button", { name: "Save as a copy…" }).click();
  await expect(places).toContainText(["Everyone", "People with access to beta"]);
  await expect(places.filter({ hasText: "alpha" })).toHaveCount(0);
});

test("a shared dashboard or session is refused outside the org and view only for readers", async ({
  page,
  auth,
  browser,
}) => {
  test.setTimeout(30_000);
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Shared "));
  const secret = await projectByApi(page, auth, org, "secret");
  await openLive(page, auth, org);
  const name = unique("Org wide ");
  const id = await saveDashboard(page, name);
  await saveSession(page);
  await expect(page).toHaveURL(/\/app\/dashboards\/sessions\/\d+$/u);
  const session = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";

  // A dashboard only people with access to the secret project may see.
  await openLive(page, auth, org);
  const hidden = unique("Secret ");
  const hiddenId = await saveDashboard(page, hidden, "People with access to secret");

  const stranger = await someoneElse(browser, auth);
  try {
    for (const path of [id, hiddenId]) {
      await stranger.page.goto(`${auth.origin}/app/dashboards/${path}`);
      await expect(stranger.page.getByText("Cannot open dashboard")).toBeVisible();
    }
    await stranger.page.goto(`${auth.origin}/app/dashboards/sessions/${session}`);
    await expect(stranger.page.getByText("Cannot open dashboard")).toBeVisible();
    await expectAccessible(stranger.page);
  } finally {
    await stranger.close();
  }

  // A member reads the org's projects but writes none, and loses the secret project.
  const closed = await page.request.patch(`${auth.origin}/api/orgs/${org}`, {
    data: { base_permission: "none" },
  });
  expect(closed.status(), await closed.text()).toBe(200);
  const member = await someoneElse(browser, auth);
  try {
    await join(page, member.page, auth, org, member.who.username);
    await member.page.goto(`${auth.origin}/app/dashboards/${id}`);
    await expect(member.page.locator("h1")).toHaveText(name);
    await expect(
      member.page.getByRole("button", { name: /^Save dashboard|^Delete…/u }),
    ).toHaveCount(0);

    await member.page.goto(`${auth.origin}/app/dashboards/${hiddenId}`);
    await expect(member.page.getByText("Cannot open dashboard")).toBeVisible();
    await member.page.goto(`${auth.origin}/app/dashboards?owner=${org}`);
    const list = member.page.getByRole("list", { name: "Dashboards" });
    await expect(list.getByRole("link", { name })).toBeVisible();
    await expect(list.getByRole("link", { name: hidden })).toHaveCount(0);
    expect(secret).toBeGreaterThan(0);
  } finally {
    await member.close();
  }
});

test("pinning a session shows its size first, and it unpins from the session and storage", async ({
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

    // Enter in the name field while the estimate loads must not pin.
    let release = () => {};
    const held = new Promise<void>((done) => {
      release = done;
    });
    const kept: string[] = [];
    page.on("request", (request) => {
      if (request.url().endsWith("/keep")) {
        kept.push(request.url());
      }
    });
    await page.route("**/pin-estimate", async (route) => {
      await held;
      await route.fallback();
    });
    await page.locator("[data-saved=session]").getByRole("button", { name: "Pin…" }).click();
    const dialog = page.getByRole("dialog", { name: "Pin this session" });
    await expect(dialog.locator("[data-estimate]")).toHaveText("Measuring what pinning holds…");
    await dialog.getByLabel("Name").press("Enter");
    release();
    await expect(dialog.locator("[data-estimate]")).toHaveText(
      /^Pinning holds about [\d.]+ [KMG]?B from 1 machine past retention\./u,
    );
    await expectAccessible(page);
    const name = unique("Incident ");
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByRole("button", { name: /^Pin session \(/u }).click();
    const badge = page.locator("[data-saved=session] [data-pinned]");
    await expect(badge).toHaveText(/^Pinned · [\d.]+ [KMG]?B$/u);
    await expect(page.locator("[data-saved=session]")).toContainText(name);
    expect(kept).toHaveLength(1);

    await page.goto(`${auth.origin}/app/dashboards?owner=${fleet.org}`);
    const pinned = page.getByRole("list", { name: "Pinned sessions" });
    await pinned.getByRole("link", { name }).click();
    await expect(page).toHaveURL(new RegExp(`/sessions/${id}$`, "u"));
    await page.locator("[data-saved=session]").getByRole("button", { name: "Unpin" }).click();
    await expect(badge).toHaveCount(0);
    await expect(
      page.locator("[data-saved=session]").getByRole("button", { name: "Pin…" }),
    ).toBeVisible();

    // Pinned again here, then unpinned from the storage tab.
    await page.locator("[data-saved=session]").getByRole("button", { name: "Pin…" }).click();
    await dialog.getByRole("button", { name: /^Pin session \(/u }).click();
    await expect(badge).toBeVisible();
    await page.goto(`${auth.origin}/app/orgs/${fleet.org}/data/storage`);
    const row = page
      .getByRole("list", { name: "Investigation sessions" })
      .getByRole("listitem")
      .filter({ hasText: name });
    await expect(row).toContainText(/Pinned · [\d.]+ [KMG]?B/u);
    await expect(page.getByText(/^1 pinned session uses/u)).toBeVisible();
    await row.getByRole("button", { name: "Unpin" }).click();
    await expect(row).toContainText("Kept · data follows retention");
    await expect(page.getByText(/^0 pinned sessions use/u)).toBeVisible();
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
  } finally {
    await fleet.stop();
  }
});

test("a session nobody kept can be kept from the storage tab", async ({ page, auth }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Keep "));
  await openLive(page, auth, org);
  await saveSession(page);
  await expect(page).toHaveURL(/\/app\/dashboards\/sessions\/\d+$/u);
  const id = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";
  await page.goto(`${auth.origin}/app/orgs/${org}/data/storage`);
  const row = page
    .getByRole("list", { name: "Investigation sessions" })
    .getByRole("listitem")
    .filter({ has: page.getByRole("link", { name: `Session ${id}` }) });
  await expect(row).toContainText("Expires in 7 days");
  await row.getByRole("button", { name: "Keep" }).click();
  await expect(row).toContainText("Kept · data follows retention");
  await expect(row.getByRole("button")).toHaveCount(0);
  for (const viewport of [VIEWPORTS.desktop, VIEWPORTS.phone]) {
    await page.setViewportSize(viewport);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
  }
});
