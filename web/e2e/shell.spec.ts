import type { Locator, Page } from "@playwright/test";

import { expect, expectAccessible, signUp, skipServices, test, unique, VIEWPORTS } from "./support";

const nav = (page: Page) => page.getByRole("navigation", { name: "Main" });

test.describe("local mode", () => {
  test("home sends you to the debugger and cloud pages are hidden", async ({ page, local }) => {
    await page.goto(`${local.origin}/app`);
    await expect(page).toHaveTitle("Microscope");
    await expect(page).toHaveURL(`${local.origin}/app/debug/start`);
    await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();

    await expect(nav(page).getByRole("link")).toHaveText(["Debugger", "Dashboards", "Visualizers"]);
    await expect(nav(page).getByRole("link", { name: "Debugger" })).toHaveAttribute(
      "aria-current",
      "true",
    );
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toHaveCount(0);

    // Cloud-only pages do not exist offline: same answer as any unknown page, no mention of cloud.
    for (const path of ["/app/machines", "/app/login", "/app/dashboards/sessions/9f2a"]) {
      await page.goto(`${local.origin}${path}`);
      await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
      await expect(page.locator("main")).not.toHaveClass(/workspace/u);
      await expect(page.getByRole("group", { name: "Workspace menus" })).toHaveCount(0);
      await expect(nav(page).locator("[aria-current]")).toHaveCount(0);
      await expect(page.getByText(/cloud/iu)).toHaveCount(0);
    }

    // Local boards never offer hosted actions.
    await page.goto(`${local.origin}/app/dashboards`);
    await expect(page.getByRole("heading", { name: "Dashboards" })).toBeVisible();
    await expect(page.getByRole("form", { name: "Scope" })).toHaveCount(0);
    await expect(page.getByText(/fleet/iu)).toHaveCount(0);
    await page.goto(`${local.origin}/app/dashboards/local`);
    await expect(page.getByLabel("Open captures")).toBeVisible();
    await expect(page.getByRole("button", { name: "Save investigation" })).toHaveCount(0);
  });

  test("Ctrl+K finds and runs a command from the keyboard", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/debug/start`);
    await page.keyboard.press("Control+k");
    const search = page.getByRole("combobox", { name: "Search commands" });
    await expect(search).toBeFocused();
    await expectAccessible(page);
    // Offline, the palette offers no cloud pages or account actions.
    const options = page.getByRole("option");
    await expect(options.filter({ hasText: "Dashboards" })).not.toHaveCount(0);
    await expect(
      options.filter({ hasText: /Home|Machines|Account|Organizations|Sign/u }),
    ).toHaveCount(0);

    await search.fill("dash");
    await expect(page.getByRole("option").first()).toContainText("Dashboards");
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL(`${local.origin}/app/dashboards`);
    await expect(search).toBeHidden();
  });

  test("Skip to content moves focus into the page without leaving it", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/debug/start?from=cli`);
    await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();
    await page.keyboard.press("Tab");
    const skip = page.getByRole("link", { name: "Skip to content" });
    await expect(skip).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(page.locator("main")).toBeFocused();
    expect(new URL(page.url()).pathname + new URL(page.url()).search).toBe(
      "/app/debug/start?from=cli",
    );
    await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();
  });

  test("the debugger fills the window and keeps navigation in File", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/debug/s/local`);
    const menus = page.getByRole("group", { name: "Workspace menus" });
    await expect(menus.getByRole("button")).toHaveText(["File", "View", "Debug"]);
    await expect(page.getByRole("banner")).toHaveCount(0);
    expect((await page.getByRole("main").boundingBox())?.x).toBe(0);

    const file = menus.getByRole("button", { name: "File" });
    const logo = page.locator("main svg:has(use[href$='logo.svg#mark'])");
    await logo.click();
    await expect(file).toHaveAttribute("aria-expanded", "false");
    await file.click();
    await expect(page.getByRole("menuitem", { name: /^Open file/u })).toBeFocused();
    await expect(page.getByRole("menuitem", { name: "Copy link" })).toBeVisible();
    await page.keyboard.press("ArrowRight");
    await expect(page.getByRole("menuitem", { name: "Layout: Balanced" })).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(menus.getByRole("button", { name: "View" })).toBeFocused();

    await file.click();
    await page.getByRole("menuitem", { name: "Search commands" }).click();
    const search = page.getByRole("combobox", { name: "Search commands" });
    await expect(search).toBeFocused();
    await search.fill("sidebar");
    await expect(page.getByRole("option", { name: /sidebar/iu })).toHaveCount(0);
    await page.keyboard.press("Escape");

    await page.keyboard.press("[");
    await page
      .getByRole("dialog", { name: "Navigation" })
      .getByRole("link", { name: "Dashboards" })
      .click();
    await expect(page).toHaveURL(`${local.origin}/app/dashboards`);
    await expect(menus).toHaveCount(0);
    await expect(nav(page)).toBeVisible();
    await expect(page.getByRole("button", { name: "Collapse sidebar" })).toBeVisible();

    await page.goto(`${local.origin}/app/dashboards/local`);
    await expect(page.getByLabel("Open captures")).toBeVisible();
    await expect(menus).toHaveCount(0);
  });

  test("unknown pages say so", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/debugger`);
    await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
    expect((await page.request.get(`${local.origin}/elsewhere`)).status()).toBe(404);
  });

  test("a server that cannot answer shows an error you can retry", async ({ page, local }) => {
    let fail = true;
    await page.route("**/api/local", (route) =>
      fail ? route.fulfill({ status: 500, body: "boom" }) : route.fallback(),
    );
    await page.goto(`${local.origin}/app/debug/start`);
    await expect(page.getByRole("alert")).toContainText("Could not reach the Microscope server");
    fail = false;
    await page.getByRole("button", { name: "Try again" }).click();
    await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();
  });

  test("phones get a sheet and 44px tap targets, and workspaces keep their menus", async ({
    page,
    local,
  }) => {
    await page.setViewportSize(VIEWPORTS.phone);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(nav(page)).toHaveCount(0);
    const menus = page.getByRole("group", { name: "Workspace menus" });
    await expect(menus.getByRole("button")).toHaveText(["File", "View", "Debug"]);
    await expect(page.getByRole("banner")).toHaveCount(0);

    const atLeast44 = async (controls: Locator) => {
      for (const control of await controls.all()) {
        const box = await control.boundingBox();
        expect(box?.height, await control.innerHTML()).toBeGreaterThanOrEqual(44);
        expect(box?.width, await control.innerHTML()).toBeGreaterThanOrEqual(44);
      }
    };
    await atLeast44(menus.getByRole("button"));

    await menus.getByRole("button", { name: "File" }).click();
    await page.getByRole("menuitem", { name: "Navigation and settings" }).click();
    const sheet = page.getByRole("dialog", { name: "Navigation" });
    await expect(sheet.getByRole("link")).toHaveText(["Debugger", "Dashboards", "Visualizers"]);
    await atLeast44(sheet.locator("nav a, [aria-haspopup]"));
    await expectAccessible(page);
    await sheet.getByRole("button", { name: "Settings" }).click();
    await expect(page.getByRole("menuitemradio", { name: "Density: Comfortable" })).toBeInViewport({
      ratio: 1,
    });
    await page.keyboard.press("Escape");
    await expect(sheet).toBeVisible();

    await sheet.getByRole("link", { name: "Dashboards" }).click();
    await expect(page).toHaveURL(`${local.origin}/app/dashboards`);
    await expect(sheet).toBeHidden();
    await expect(page.getByRole("button", { name: "Open navigation" })).toBeVisible();
  });

  test("the sidebar folds with its button or [ and stays folded across reloads", async ({
    page,
    local,
  }) => {
    await page.goto(`${local.origin}/app/debug/start`);
    await page.getByRole("button", { name: "Collapse sidebar" }).click();
    await page.reload();
    const unfold = page.getByRole("button", { name: "Expand sidebar" });
    await expect(unfold).toBeVisible();
    await expectAccessible(page);
    await nav(page).getByRole("link", { name: "Visualizers" }).click();
    await expect(page).toHaveURL(`${local.origin}/app/visualizers`);
    await expect(unfold).toBeVisible();
    await page.keyboard.press("[");
    await expect(page.getByRole("button", { name: "Collapse sidebar" })).toBeVisible();
  });

  test("appearance choices stick across reloads", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/dashboards`);
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitemradio", { name: "Mode: Dark" }).click();
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitemradio", { name: "Density: Comfortable" }).click();
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitem", { name: "Theme and fonts…" }).click();
    const dialog = page.getByRole("dialog", { name: "Theme and fonts" });
    await dialog.getByText("Tidepool", { exact: true }).click();
    await dialog.getByLabel("Code font").selectOption("fira");
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    await page.reload();
    const root = page.locator("html");
    await expect(root).toHaveAttribute("data-theme", "tidepool");
    await expect(root).toHaveAttribute("data-ui-font", "hanken");
    await expect(root).toHaveAttribute("data-code-font", "fira");
    await expect(root).toHaveAttribute("data-mode", "dark");
    await expect(root).toHaveAttribute("data-density", "comfortable");
    await expect(nav(page).getByRole("link").first()).toHaveCSS("height", "36px");
    await page.getByRole("button", { name: "Settings" }).click();
    await expect(page.getByRole("menuitemradio", { name: "Mode: Dark" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
  });
});

test.describe("cloud mode", () => {
  test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

  test("reads services' features, signs in, and signs out", async ({ page, cloud }) => {
    await page.goto(`${cloud.origin}/app`);
    await expect(nav(page)).toHaveCount(0);
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toBeVisible();

    const username = await signUp(page, cloud.origin);
    await page.reload();
    const account = page.getByRole("button", { name: `Account: ${username}` });
    await expect(account).toBeVisible();

    await page.goto(`${cloud.origin}/app/debug/start`);
    await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();

    await page.goto(`${cloud.origin}/app/machines`);
    await expect(page.getByRole("heading", { name: "Machines" })).toBeVisible();
    await expect(nav(page).locator("[aria-current]")).toHaveText("Machines");
    await expect(page.getByRole("link", { name: "Projects", exact: true })).toHaveAttribute(
      "href",
      "/app/projects",
    );

    await page.goto(`${cloud.origin}/app/dashboards/live`);
    await expect(page.getByRole("button", { name: "More actions" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Save investigation" })).toBeVisible();
    await expect(page.getByRole("heading", { level: 1 })).toHaveText("Live fleet");
    await nav(page).getByRole("link", { name: "Dashboards" }).click();
    await expect(page.getByRole("heading", { level: 1 })).toHaveText("Dashboards");
    await expect(page.getByRole("navigation", { name: "Breadcrumb" })).toHaveCount(0);

    await account.click();
    await page.getByRole("menuitem", { name: "Sign out" }).click();
    await page
      .getByRole("dialog", { name: "Sign out?" })
      .getByRole("button", { name: "Sign out" })
      .click();
    await expect(page).toHaveURL(`${cloud.origin}/app/login`);
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toBeVisible();
    expect((await page.request.get(`${cloud.origin}/api/users/me`)).status()).toBe(401);
  });

  test("Dashboards keeps the organization in the URL and undoes it with Back", async ({
    page,
    cloud,
  }) => {
    await signUp(page, cloud.origin);
    const name = unique("Team ");
    const made = await page.request.post(`${cloud.origin}/api/orgs`, { data: { name } });
    expect(made.status(), await made.text()).toBe(201);
    const org = ((await made.json()) as { id: number }).id;

    await page.goto(`${cloud.origin}/app/dashboards`);
    const live = page.getByRole("link", { name: "Live fleet" });
    await expect(live).toHaveAttribute("href", "/app/dashboards/live");
    await page.getByLabel("Organization", { exact: true }).selectOption({ label: name });
    await expect(page).toHaveURL(`${cloud.origin}/app/dashboards?owner=${org}`);
    await expect(live).toHaveAttribute("href", `/app/dashboards/live?org=${org}`);
    await expect(page.getByRole("link", { name: /Service health/u })).toHaveAttribute(
      "href",
      `/app/dashboards/service-health?org=${org}`,
    );

    await page.goBack();
    await expect(page.getByLabel("Organization", { exact: true })).toHaveValue("-1");
    await expect(live).toHaveAttribute("href", "/app/dashboards/live");
  });

  test("email links from services land on /app pages", async ({ page, cloud }) => {
    const start = await page.request.post(`${cloud.origin}/api/cli/login/start`, {
      data: { label: "e2e" },
    });
    expect(start.status()).toBe(201);
    const { verify_url: verify } = (await start.json()) as { verify_url: string };
    expect(verify).toMatch(new RegExp(`^${cloud.origin}/app/cli-login\\?code=`, "u"));
    await page.goto(verify);
    await expect(page.getByRole("heading", { name: "Approve CLI login" })).toBeVisible();
  });
});
