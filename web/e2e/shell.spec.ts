import type { Page } from "@playwright/test";

import {
  expect,
  expectAccessible,
  expectNoHorizontalOverflow,
  signUp,
  skipServices,
  test,
  VIEWPORTS,
} from "./support";

const nav = (page: Page) => page.getByRole("navigation", { name: "Products" });

async function setTheme(page: Page, theme: "light" | "dark") {
  await page.evaluate((each) => {
    document.documentElement.dataset.theme = each;
  }, theme);
}

async function checkLayouts(page: Page, origin: string, paths: readonly string[]) {
  for (const path of paths) {
    await page.goto(`${origin}${path}`);
    await expect(page.locator("main h1")).toBeAttached();
    for (const theme of ["light", "dark"] as const) {
      await setTheme(page, theme);
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
    }
  }
}

test.describe("local mode", () => {
  test("home sends you to the debugger and cloud pages are hidden", async ({ page, local }) => {
    await page.goto(`${local.origin}/app`);
    await expect(page).toHaveURL(`${local.origin}/app/debug/start`);
    await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();

    await expect(nav(page).getByRole("link")).toHaveText(["Debugger", "Profiler"]);
    await expect(nav(page).getByRole("link", { name: "Debugger" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toHaveCount(0);

    // Cloud-only pages do not exist offline: same answer as any unknown page, no mention of cloud.
    for (const path of ["/app/machines", "/app/login", "/app/profiler/sessions/9f2a"]) {
      await page.goto(`${local.origin}${path}`);
      await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
      await expect(page.locator("main")).not.toHaveClass(/workspace/u);
      await expect(page.getByRole("group", { name: "Workspace menus" })).toHaveCount(0);
      await expect(page.getByRole("link", { name: "Profiler" })).not.toHaveAttribute(
        "aria-current",
        "page",
      );
      await expect(page.getByText(/cloud/iu)).toHaveCount(0);
    }
    await expectAccessible(page);

    // The Profiler has no fleet offline: no scope bar, and its workspace cannot pin sessions.
    await page.goto(`${local.origin}/app/profiler`);
    await expect(page.getByRole("heading", { name: "Profiler" })).toBeVisible();
    await expect(page.getByRole("form", { name: "Scope" })).toHaveCount(0);
    await expect(page.getByText(/fleet/iu)).toHaveCount(0);
    await page.goto(`${local.origin}/app/profiler/local`);
    await page.getByRole("button", { name: "Profile", exact: true }).click();
    await expect(page.getByRole("menuitem")).toHaveText(["Compare with…"]);
  });

  test("Ctrl+K finds and runs a command from the keyboard", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/debug/start`);
    await page.keyboard.press("Control+k");
    const search = page.getByRole("combobox", { name: "Search commands" });
    await expect(search).toBeFocused();
    await expectAccessible(page);
    // Offline, the palette offers no cloud pages or account actions.
    const options = page.getByRole("option");
    await expect(options.filter({ hasText: "Profiler" })).not.toHaveCount(0);
    await expect(
      options.filter({ hasText: /Home|Machines|Account|Organizations|Sign/u }),
    ).toHaveCount(0);

    await search.fill("prof");
    await expect(page.getByRole("option").first()).toContainText("Profiler");
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL(`${local.origin}/app/profiler`);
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

  test("workspaces own the menu slot only while they are open", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/debug/s/local`);
    const menus = page.getByRole("group", { name: "Workspace menus" });
    await expect(menus.getByRole("button")).toHaveText(["File", "View", "Debug"]);

    await menus.getByRole("button", { name: "File" }).click();
    await expect(page.getByRole("menuitem", { name: "Copy link" })).toBeFocused();
    await page.keyboard.press("ArrowRight");
    await expect(page.getByRole("menuitem", { name: "Layout: Runtime first" })).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(menus.getByRole("button", { name: "View" })).toBeFocused();

    await nav(page).getByRole("link", { name: "Profiler" }).click();
    await expect(page).toHaveURL(`${local.origin}/app/profiler`);
    await expect(menus).toHaveCount(0);

    await page.goto(`${local.origin}/app/profiler/local`);
    await expect(menus.getByRole("button")).toHaveText(["File", "View", "Profile"]);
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

  for (const [name, viewport] of Object.entries(VIEWPORTS)) {
    test(`${name} layout has no sideways scroll and passes axe in both themes`, async ({
      page,
      local,
    }) => {
      await page.setViewportSize(viewport);
      await checkLayouts(page, local.origin, [
        "/app/debug/start",
        "/app/profiler",
        "/app/debug/s/local",
        "/app/profiler/local",
      ]);
    });
  }

  test("phones get a drawer, a page title, and 44px tap targets", async ({ page, local }) => {
    await page.setViewportSize(VIEWPORTS.phone);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(nav(page)).toBeHidden();
    const banner = page.getByRole("banner");
    await expect(
      banner.getByText("Debugger", { exact: true }).filter({ visible: true }),
    ).toBeVisible();

    for (const control of await banner.locator("button, a").all()) {
      if (await control.isVisible()) {
        const box = await control.boundingBox();
        expect(box?.height, await control.innerHTML()).toBeGreaterThanOrEqual(44);
        expect(box?.width, await control.innerHTML()).toBeGreaterThanOrEqual(44);
      }
    }

    await page.getByRole("button", { name: "Open navigation" }).click();
    const drawer = page.getByRole("dialog", { name: "Navigation" });
    await expect(drawer.getByRole("heading", { name: "Debug" })).toBeVisible();
    await expect(drawer.getByRole("region", { name: "Settings" })).toBeVisible();
    await expect(drawer.getByRole("link")).toHaveText(["Debugger", "Profiler"]);
    await expect(
      drawer.getByRole("button", { name: /^(Sign (in|up|out)|Account|Organizations)/u }),
    ).toHaveCount(0);
    await expectAccessible(page);

    // The drawer is taller than a phone, so its last item must be reachable by scrolling.
    const last = drawer.getByRole("button", { name: "Density: Comfortable" });
    await drawer.hover();
    // Firefox caps how far one wheel event scrolls, so keep scrolling as a person would.
    await expect(async () => {
      await page.mouse.wheel(0, 600);
      await expect(last).toBeInViewport({ ratio: 1, timeout: 200 });
    }).toPass();

    await drawer.getByRole("link", { name: "Profiler" }).click();
    await expect(page).toHaveURL(`${local.origin}/app/profiler`);
    await expect(drawer).toBeHidden();
  });

  test("theme and density choices stick across reloads", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/profiler`);
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitemradio", { name: "Theme: Dark" }).click();
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitemradio", { name: "Density: Comfortable" }).click();
    await page.reload();
    const root = page.locator("html");
    await expect(root).toHaveAttribute("data-theme", "dark");
    await expect(root).toHaveAttribute("data-density", "comfortable");
    await expect(page.getByRole("banner")).toHaveCSS("height", "40px");
    await page.getByRole("button", { name: "Settings" }).click();
    await expect(page.getByRole("menuitemradio", { name: "Theme: Dark" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
  });
});

test.describe("cloud mode", () => {
  test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

  test("reads services' features, signs in, and signs out", async ({ page, cloud }) => {
    await page.goto(`${cloud.origin}/app/profiler`);
    await expect(nav(page).getByRole("link")).toHaveText([
      "Home",
      "Debugger",
      "Profiler",
      "Machines",
    ]);
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toBeVisible();

    const username = await signUp(page, cloud.origin);
    await page.reload();
    const account = page.getByRole("button", { name: `Account: ${username}` });
    await expect(account).toBeVisible();

    await page.goto(`${cloud.origin}/app/machines`);
    await expect(page.getByRole("heading", { name: "Machines" })).toBeVisible();
    await expectAccessible(page);

    await page.goto(`${cloud.origin}/app/profiler/sessions/9f2a`);
    await page.getByRole("button", { name: "Profile", exact: true }).click();
    await expect(page.getByRole("menuitem")).toHaveText(["Compare with…", "Pin session"]);
    await page.keyboard.press("Escape");

    await account.click();
    await page.getByRole("menuitem", { name: "Sign out" }).click();
    await expect(page).toHaveURL(`${cloud.origin}/app/login`);
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toBeVisible();
    expect((await page.request.get(`${cloud.origin}/api/users/me`)).status()).toBe(401);
  });

  test("filters and time ranges live in the URL, survive reloads, and undo with Back", async ({
    page,
    cloud,
  }) => {
    await page.goto(`${cloud.origin}/app/profiler`);
    await page.getByLabel("Time range").selectOption({ label: "Last 15 minutes" });
    await expect(page).toHaveURL(/\?range=15m$/u);

    await page.getByLabel("New filter").fill("env=prod");
    await page.getByRole("button", { name: "Add filter" }).click();
    await page.getByLabel("New filter").fill("region=us,east:1");
    await page.keyboard.press("Enter");
    await expect(page.getByText("where env=prod and region=us,east:1")).toBeVisible();

    // A copied link, or a reload, opens the same view. A fresh page stands in for a reload
    // because Playwright's Firefox reload adds a history entry that real reloads do not.
    const other = await page.context().newPage();
    await other.goto(page.url());
    await expect(other.getByLabel("Time range")).toHaveValue("900");
    await expect(
      other.getByText("Showing Last 15 minutes where env=prod and region=us,east:1."),
    ).toBeVisible();
    await other.close();

    await page.goBack();
    await expect(page.getByText("Showing Last 15 minutes where env=prod.")).toBeVisible();
    await page.goBack();
    await expect(page.getByText("Showing Last 15 minutes.")).toBeVisible();
    await page.goBack();
    await expect(page.getByText("Showing Last hour.")).toBeVisible();
    await expect(page).toHaveURL(`${cloud.origin}/app/profiler`);
    await page.goForward();
    await expect(page.getByLabel("Time range")).toHaveValue("900");
  });

  test("a shared time range that is not a preset still shows in the picker", async ({
    page,
    cloud,
  }) => {
    await page.goto(`${cloud.origin}/app/profiler?range=30m`);
    await expect(page.getByLabel("Time range")).toHaveValue("1800");
    await expect(page.getByLabel("Time range").locator("option:checked")).toHaveText("Last 30m");
    await page.getByLabel("Time range").selectOption({ label: "Last day" });
    await expect(page).toHaveURL(/\?range=1d$/u);
  });

  for (const [name, viewport] of Object.entries(VIEWPORTS)) {
    test(`${name} layout of cloud pages has no sideways scroll and passes axe`, async ({
      page,
      cloud,
    }) => {
      await page.setViewportSize(viewport);
      await checkLayouts(page, cloud.origin, [
        "/app/profiler?filter=service:checkout-api-production-east",
        "/app/machines",
        "/app/profiler/sessions/9f2a",
      ]);
    });
  }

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
