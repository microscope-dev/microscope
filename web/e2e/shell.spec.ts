import type { Page } from "@playwright/test";

import {
  expect,
  expectAccessible,
  expectNoHorizontalOverflow,
  signUp,
  skipServices,
  test,
  unique,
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

    await expect(nav(page).getByRole("link")).toHaveText(["Debugger", "Dashboards"]);
    await expect(nav(page).getByRole("link", { name: "Debugger" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toHaveCount(0);

    // Cloud-only pages do not exist offline: same answer as any unknown page, no mention of cloud.
    for (const path of ["/app/machines", "/app/login", "/app/dashboards/sessions/9f2a"]) {
      await page.goto(`${local.origin}${path}`);
      await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
      await expect(page.locator("main")).not.toHaveClass(/workspace/u);
      await expect(page.getByRole("group", { name: "Workspace menus" })).toHaveCount(0);
      await expect(page.getByRole("link", { name: "Dashboards" })).not.toHaveAttribute(
        "aria-current",
        "page",
      );
      await expect(page.getByText(/cloud/iu)).toHaveCount(0);
    }
    await expectAccessible(page);

    // Local boards never offer hosted actions.
    await page.goto(`${local.origin}/app/dashboards`);
    await expect(page.getByRole("heading", { name: "Dashboards" })).toBeVisible();
    await expect(page.getByRole("form", { name: "Scope" })).toHaveCount(0);
    await expect(page.getByText(/fleet/iu)).toHaveCount(0);
    await page.goto(`${local.origin}/app/dashboards/local`);
    await expect(page.getByLabel("Open captures")).toBeVisible();
    await expect(page.getByRole("button", { name: "Save session…" })).toHaveCount(0);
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

    await nav(page).getByRole("link", { name: "Dashboards" }).click();
    await expect(page).toHaveURL(`${local.origin}/app/dashboards`);
    await expect(menus).toHaveCount(0);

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

  for (const [name, viewport] of Object.entries(VIEWPORTS)) {
    test(`${name} layout has no sideways scroll and passes axe in both themes`, async ({
      page,
      local,
    }) => {
      await page.setViewportSize(viewport);
      await checkLayouts(page, local.origin, [
        "/app/debug/start",
        "/app/dashboards",
        "/app/debug/s/local",
        "/app/dashboards/local",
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
    await expect(drawer.getByRole("link")).toHaveText(["Debugger", "Dashboards"]);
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

    await drawer.getByRole("link", { name: "Dashboards" }).click();
    await expect(page).toHaveURL(`${local.origin}/app/dashboards`);
    await expect(drawer).toBeHidden();
  });

  test("theme and density choices stick across reloads", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/dashboards`);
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
    await page.goto(`${cloud.origin}/app`);
    await expect(nav(page).getByRole("link")).toHaveText(["Projects", "Dashboards", "Machines"]);
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toBeVisible();

    const username = await signUp(page, cloud.origin);
    await page.reload();
    const account = page.getByRole("button", { name: `Account: ${username}` });
    await expect(account).toBeVisible();

    await page.goto(`${cloud.origin}/app/debug/start`);
    await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();

    await page.goto(`${cloud.origin}/app/machines`);
    await expect(page.getByRole("heading", { name: "Machines" })).toBeVisible();
    await expectAccessible(page);

    await page.goto(`${cloud.origin}/app/dashboards/live`);
    await expect(page.getByRole("button", { name: "Save as a copy…" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Save session…" })).toBeVisible();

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

  test("the Dashboards hub keeps its owner in the URL and undoes it with Back", async ({
    page,
    cloud,
  }) => {
    await signUp(page, cloud.origin);
    const name = unique("Hub ");
    const made = await page.request.post(`${cloud.origin}/api/orgs`, { data: { name } });
    expect(made.status(), await made.text()).toBe(201);
    const org = ((await made.json()) as { id: number }).id;

    await page.goto(`${cloud.origin}/app/dashboards`);
    const live = page.getByRole("link", { name: "Explore the live fleet" });
    await expect(live).toHaveAttribute("href", "/app/dashboards/live");
    await page.getByLabel("Owner").selectOption({ label: name });
    await expect(page).toHaveURL(`${cloud.origin}/app/dashboards?owner=${org}`);
    await expect(live).toHaveAttribute("href", `/app/dashboards/live?org=${org}`);
    await expect(page.getByText(`Live data from ${name}'s machines`)).toBeVisible();

    await page.goBack();
    await expect(page.getByLabel("Owner")).toHaveValue("0");
    await expect(live).toHaveAttribute("href", "/app/dashboards/live");
  });

  for (const [name, viewport] of Object.entries(VIEWPORTS)) {
    test(`${name} layout of cloud pages has no sideways scroll and passes axe`, async ({
      page,
      cloud,
    }) => {
      await page.setViewportSize(viewport);
      await signUp(page, cloud.origin);
      await checkLayouts(page, cloud.origin, [
        "/app/dashboards",
        "/app/machines",
        "/app/dashboards/live",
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
