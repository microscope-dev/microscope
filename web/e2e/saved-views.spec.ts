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

// A rearranged layout: Over Time on top, Breakdown active beside By Machine, Call Tree first.
const LAYOUT = "_c300.700-o-_r400.600-b*m-c*ft";
const SAVED = ["org", "range", "filter", "layout", "tree", "bd"] as const;

const saved = (page: Page) =>
  Object.fromEntries(SAVED.map((name) => [name, new URL(page.url()).searchParams.get(name)]));

async function fileMenu(page: Page, item: string) {
  await page.getByRole("button", { name: "File", exact: true }).click();
  await page.getByRole("menuitem", { name: item }).click();
}

/** Saves the open workspace as a dashboard through the UI and returns its id. */
async function saveDashboard(page: Page, name: string, place?: string): Promise<string> {
  await fileMenu(page, "Save as a new dashboard…");
  const dialog = page.getByRole("dialog", { name: "Save as a dashboard" });
  await dialog.getByLabel("Name").fill(name);
  if (place) {
    await dialog.getByLabel("Who can see it").selectOption({ label: place });
  }
  await dialog.getByRole("button", { name: "Save dashboard" }).click();
  await expect(page).toHaveURL(/\/app\/profiler\/dashboards\/\d+\?/u);
  await expect(page.locator("[data-saved=dashboard]")).toContainText(name);
  return /dashboards\/(\d+)/u.exec(page.url())?.[1] ?? "";
}

async function openLive(page: Page, app: AuthApp, org: number) {
  await page.setViewportSize(VIEWPORTS.desktop);
  await page.goto(
    `${app.origin}/app/profiler/live?org=${org}&range=15m&filter=service.name%3Acheckout&tree=bottom&bd=process.name&layout=${LAYOUT}`,
  );
  await expect(page.getByRole("tab", { name: "Breakdown" })).toHaveAttribute(
    "aria-selected",
    "true",
  );
}

test("a dashboard saves, reopens the same from the hub, and can be edited and deleted", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Dash "));
  await openLive(page, auth, org);
  const before = saved(page);
  expect(before.layout).toBe(LAYOUT);

  const name = unique("Checkout ");
  const id = await saveDashboard(page, name);

  // The hub's link is bare; the dashboard puts its own scope and layout into the URL.
  await page.goto(`${auth.origin}/app/profiler?owner=${org}`);
  await page.getByRole("list", { name: "Dashboards" }).getByRole("link", { name }).click();
  await expect(page).toHaveURL(new RegExp(`/dashboards/${id}\\?`, "u"));
  expect(saved(page)).toStrictEqual(before);
  await expect(page.getByRole("tab", { name: "Breakdown" })).toHaveAttribute(
    "aria-selected",
    "true",
  );
  await expect(page.getByRole("tab", { name: "Call Tree" })).toHaveAttribute(
    "aria-selected",
    "true",
  );
  await expectAccessible(page);

  // Edit: a wider window, saved, then opened bare again.
  await page
    .getByRole("group", { name: "Fleet scope" })
    .getByLabel("Time range")
    .selectOption({ label: "Last 6 hours" });
  await expect(page).toHaveURL(/[?&]range=6h(&|$)/u);
  await fileMenu(page, "Save dashboard");
  await expect(page.getByText(`Saved ${name}`)).toBeVisible();
  await page.goto(`${auth.origin}/app/profiler/dashboards/${id}`);
  await expect(page).toHaveURL(/[?&]range=6h(&|$)/u);
  expect(saved(page)).toStrictEqual({ ...before, range: "6h" });

  // A link that carries a scope but another org, or none, still opens the dashboard's org.
  for (const search of ["?range=15m", "?org=999999999&range=15m"]) {
    await page.goto(`${auth.origin}/app/profiler/dashboards/${id}${search}`);
    await expect(page).toHaveURL(/[?&]range=15m(&|$)/u);
    await expect.poll(() => saved(page).org).toBe(String(org));
    await expect(page.locator("[data-saved=dashboard]")).toContainText(name);
  }

  const renamed = unique("Renamed ");
  await fileMenu(page, "Rename dashboard…");
  const rename = page.getByRole("dialog", { name: "Rename dashboard" });
  await expect(rename.getByLabel("Name")).toHaveValue(name);
  await rename.getByLabel("Name").fill(renamed);
  await rename.getByRole("button", { name: "Rename" }).click();
  await expect(page.locator("[data-saved=dashboard]")).toContainText(renamed);

  await fileMenu(page, "Delete dashboard…");
  await page
    .getByRole("dialog", { name: "Delete dashboard" })
    .getByRole("button", { name: "Delete dashboard" })
    .click();
  await expect(page).toHaveURL(`${auth.origin}/app/profiler?owner=${org}`);
  const list = page.getByRole("list", { name: "Dashboards" });
  await expect(list.getByRole("link", { name: "Fleet overview" })).toBeVisible();
  await expect(list.getByRole("link", { name: renamed })).toHaveCount(0);
  await page.goto(`${auth.origin}/app/profiler/dashboards/${id}`);
  await expect(page.getByText("No such dashboard")).toBeVisible();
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
  await fileMenu(page, "Save as a new dashboard…");
  await expect(places).toContainText(["Everyone", "People with access to alpha"]);
  await dialog.getByRole("button", { name: "Cancel" }).click();

  await moveTo(page, page.url().replace(`org=${first}`, `org=${second}`));
  await fileMenu(page, "Save as a new dashboard…");
  await expect(places).toContainText(["Everyone", "People with access to beta"]);
  await expect(places.filter({ hasText: "alpha" })).toHaveCount(0);
});

/** A built-in dashboard names its org in the link, so another org there is another fleet. */
test("a built-in dashboard follows the org in its link", async ({ page, auth }) => {
  await signedIn(page, auth);
  const first = await orgByApi(page, auth, unique("First "));
  const second = await orgByApi(page, auth, unique("Second "));
  await page.setViewportSize(VIEWPORTS.desktop);
  await page.goto(`${auth.origin}/app/profiler/dashboards/fleet-overview?org=${first}`);
  await expect(page.locator("[data-saved=dashboard]")).toContainText("Fleet overview");
  await expect.poll(() => saved(page).org).toBe(String(first));
  const url = new URL(page.url());
  url.searchParams.set("org", String(second));
  await moveTo(page, url.toString());
  await expect(page.locator("[data-saved=dashboard]")).toContainText("Fleet overview");
  await expect(page.getByRole("group", { name: "Fleet scope" })).toBeVisible();
  expect(saved(page).org).toBe(String(second));
});

test("a shared dashboard or session is refused outside the org and view only for readers", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Shared "));
  const secret = await projectByApi(page, auth, org, "secret");
  await openLive(page, auth, org);
  const name = unique("Org wide ");
  const id = await saveDashboard(page, name);
  await fileMenu(page, "Start an investigation session");
  await expect(page).toHaveURL(/\/app\/profiler\/sessions\/\d+\?/u);
  const session = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";

  // A dashboard only people with access to the secret project may see.
  await openLive(page, auth, org);
  const hidden = unique("Secret ");
  const hiddenId = await saveDashboard(page, hidden, "People with access to secret");

  const stranger = await someoneElse(browser, auth);
  try {
    for (const path of [`dashboards/${id}`, `dashboards/${hiddenId}`]) {
      await stranger.page.goto(`${auth.origin}/app/profiler/${path}`);
      await expect(stranger.page.getByText("No such dashboard")).toBeVisible();
    }
    await stranger.page.goto(`${auth.origin}/app/profiler/sessions/${session}`);
    await expect(stranger.page.getByText("No such session")).toBeVisible();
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
    await member.page.setViewportSize(VIEWPORTS.desktop);
    await member.page.goto(`${auth.origin}/app/profiler/dashboards/${id}`);
    await expect(member.page.locator("[data-saved=dashboard]")).toContainText("View only");
    await member.page.getByRole("button", { name: "File", exact: true }).click();
    await expect(member.page.getByRole("menuitem")).toHaveText([
      "Copy link",
      "Save as a new dashboard…",
      "Start an investigation session",
    ]);
    await member.page.keyboard.press("Escape");

    await member.page.goto(`${auth.origin}/app/profiler/dashboards/${hiddenId}`);
    await expect(member.page.getByText("No such dashboard")).toBeVisible();
    await member.page.goto(`${auth.origin}/app/profiler?owner=${org}`);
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
  const fleet = await recordingFleet(page, auth);
  try {
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${auth.origin}/app/profiler/live?org=${fleet.org}&range=15m&refresh=5s`);
    const machines = page.getByRole("list", { name: "Machines, furthest from the median first" });
    await expect(
      machines.getByRole("button", { name: new RegExp(fleet.hostname, "u") }),
    ).toBeVisible({ timeout: 30_000 });
    // The session's filter picker reads what the session holds, past retention too.
    const asked = page.waitForRequest(
      (request) =>
        request.url().endsWith("/api/query/dimensions") &&
        typeof (request.postDataJSON() as { session_id?: unknown }).session_id === "number",
    );
    await fileMenu(page, "Start an investigation session");
    await expect(page).toHaveURL(/\/app\/profiler\/sessions\/\d+\?/u);
    const id = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";
    // The session freezes the window it was started on.
    await expect(page).toHaveURL(/[?&]range=\d+-\d+(&|$)/u);

    await asked;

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
    await dialog.getByRole("button", { name: /^Pin session \([\d.]+ [KMG]?B\)$/u }).click();
    const badge = page.locator("[data-saved=session] [data-pinned]");
    await expect(badge).toHaveText(/^Pinned · [\d.]+ [KMG]?B$/u);
    await expect(page.locator("[data-saved=session]")).toContainText(name);
    expect(kept).toHaveLength(1);
    // The File menu follows the pin.
    await page.getByRole("button", { name: "File", exact: true }).click();
    await expect(page.getByRole("menuitem", { name: "Unpin session" })).toBeVisible();
    await page.keyboard.press("Escape");

    await page.goto(`${auth.origin}/app/profiler?owner=${fleet.org}`);
    const pinned = page.getByRole("list", { name: "Pinned sessions" });
    await pinned.getByRole("link", { name }).click();
    await expect(page).toHaveURL(new RegExp(`/sessions/${id}\\?`, "u"));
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
  await fileMenu(page, "Start an investigation session");
  await expect(page).toHaveURL(/\/app\/profiler\/sessions\/\d+\?/u);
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
