import type { Page } from "@playwright/test";

import {
  capture,
  cliToken,
  createProject,
  cloudApp,
  expect,
  expectAccessible,
  expectNoHorizontalOverflow,
  localApp,
  signUp,
  skipServices,
  test,
  uploadCapture,
  VIEWPORTS,
} from "./support";

const HEAD = capture("shop-head.usprof");

const scope = (page: Page) => page.getByRole("group", { name: "Capture scope" });

function rowsOf(page: Page, grid: string): Promise<string[]> {
  return page.getByRole("grid", { name: grid }).getByRole("row").allInnerTexts();
}

const fileMenu = (page: Page) =>
  page
    .getByRole("group", { name: "Workspace menus" })
    .getByRole("button", { name: "File", exact: true });

/** Every pane's text, with the scope's filters applied, once each pane has answered. */
async function snapshot(page: Page) {
  const menus = page.getByRole("group", { name: "Workspace menus" });
  await menus.getByRole("button", { name: "View" }).click();
  await page.getByRole("menuitem", { name: "Layout: Syscalls" }).click();
  await expect(page.getByRole("grid", { name: "Syscalls" }).getByRole("row")).not.toHaveCount(0);
  await expect(page.getByRole("grid", { name: "Syscall log" }).getByRole("row")).not.toHaveCount(0);
  const syscalls = await rowsOf(page, "Syscalls");
  const log = await rowsOf(page, "Syscall log");
  const lanes = await page.getByText(/^\d+ lanes\./u).innerText();

  await menus.getByRole("button", { name: "View" }).click();
  await page.getByRole("menuitem", { name: "Layout: Overview" }).click();
  await page.getByRole("tab", { name: "Top Functions", exact: true }).first().click();
  const functions = page.getByRole("grid", { name: "Top functions" });
  await expect(functions.getByRole("row")).not.toHaveCount(0);
  await page.getByRole("tab", { name: "Call Tree", exact: true }).first().click();
  const tree = page.getByRole("tree", { name: "Call tree" });
  await tree.getByRole("treeitem").first().click();
  await expect(tree.getByRole("treeitem").nth(1)).toBeVisible();
  return {
    scope: (await scope(page).innerText())
      .replace("on microscope.dev", "")
      .replaceAll(/\s+/gu, " "),
    functions: await rowsOf(page, "Top functions"),
    tree: await tree.getByRole("treeitem").allInnerTexts(),
    syscalls,
    log,
    lanes,
  };
}

test.describe("cloud captures", () => {
  test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

  test("open in the browser and on services alike", async ({ page, cloud }) => {
    await page.setViewportSize(VIEWPORTS.desktop);
    await signUp(page, cloud.origin);
    await createProject(page, cloud.origin);
    const id = await uploadCapture(page, cloud.origin, HEAD);
    const downloads: string[] = [];
    const queries: string[] = [];
    page.on("request", (request) => {
      if (request.url().endsWith("/download")) {
        downloads.push(request.url());
      } else if (request.url().endsWith("/query")) {
        queries.push(request.url());
      }
    });

    // A window and a stack filter, so both engines answer the same narrowed question.
    const filters = "range=0-1500000000&tf=drop%3Ahash_key";
    await page.goto(`${cloud.origin}/app/profiler/captures/${id}?${filters}`);
    await expect(scope(page)).toContainText("shop-head.usprof");
    await expect(scope(page).getByText("on microscope.dev")).toHaveCount(0);
    const browserView = await snapshot(page);
    expect(downloads).toHaveLength(1);
    expect(queries).toHaveLength(0);
    expect(browserView.functions.join("\n")).not.toContain("hash_key");
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);

    await page.goto(`${cloud.origin}/app/profiler/captures/${id}?${filters}&engine=server`);
    await expect(scope(page).getByText("on microscope.dev")).toBeVisible();
    const serverView = await snapshot(page);
    expect(downloads).toHaveLength(1);
    expect(queries.length).toBeGreaterThan(5);
    expect(serverView).toEqual(browserView);

    // Comparing needs both captures in the browser.
    await page
      .getByRole("group", { name: "Workspace menus" })
      .getByRole("button", { name: "Profile" })
      .click();
    await page.getByRole("menuitem", { name: "Compare with…" }).click();
    await expect(page.getByText("cannot be compared in the browser")).toBeVisible();
  });

  test("only project readers can open a capture", async ({ page, browser, cloud }) => {
    await signUp(page, cloud.origin);
    await createProject(page, cloud.origin);
    const id = await uploadCapture(page, cloud.origin, HEAD);

    // Someone outside the project gets the same answer as for a capture that does not exist.
    const stranger = await browser.newPage();
    try {
      await signUp(stranger, cloud.origin);
      for (const link of ["", "?engine=server"]) {
        await stranger.goto(`${cloud.origin}/app/profiler/captures/${id}${link}`);
        await expect(stranger.getByRole("alert")).toContainText(
          "No capture has this link, or you cannot read its project.",
        );
        await expect(scope(stranger)).toHaveCount(0);
      }
      const asked = await stranger.request.post(`${cloud.origin}/api/captures/${id}/query`, {
        data: { method: "profile", params: {} },
      });
      expect(asked.status()).toBe(404);
      await expectAccessible(stranger);
    } finally {
      await stranger.close();
    }

    const nobody = await browser.newPage();
    try {
      await nobody.goto(`${cloud.origin}/app/profiler/captures/${id}`);
      await expect(nobody.getByRole("alert")).toContainText("Sign in to open this capture.");
    } finally {
      await nobody.close();
    }
  });

  test("microscope web uploads a capture it was started with", async ({ page, browser }) => {
    // Its own services, so the account's one project is where the capture goes.
    const cloud = await cloudApp();
    const account = await browser.newPage();
    try {
      await signUp(account, cloud.origin);
      await createProject(account, cloud.origin);
      const token = await cliToken(account, cloud.origin);
      const app = await localApp([HEAD], {
        env: { MICROSCOPE_SERVER: cloud.api, MICROSCOPE_TOKEN: token },
      });
      try {
        await page.goto(app.view);
        await fileMenu(page).click();
        await expect(page.getByRole("menuitem", { name: "Open capture…" })).toBeVisible();
        await expect(page.getByRole("menuitem", { name: /^Upload/u })).toHaveCount(0);
        const refused = await page.request.post(`${app.origin}/api/captures/0/upload`, {
          data: { project: "" },
          headers: { origin: app.origin },
        });
        expect(refused.status()).toBe(403);

        await page.goto(app.control);
        await expect(scope(page)).toContainText("shop-head.usprof");
        await fileMenu(page).click();
        await page.getByRole("menuitem", { name: "Upload to microscope.dev…" }).click();
        const dialog = page.getByRole("dialog", { name: "Upload shop-head.usprof" });
        await expectAccessible(page);
        await dialog.getByRole("button", { name: "Upload", exact: true }).click();
        await expect(dialog.getByRole("status")).toContainText("Uploaded to");
        const link = dialog.getByRole("link", { name: "Open it on microscope.dev" });
        const href = (await link.getAttribute("href")) ?? "";
        expect(href).toMatch(new RegExp(`^${cloud.origin}/app/profiler/captures/\\d+$`, "u"));

        await account.goto(href);
        await expect(scope(account)).toContainText("shop-head.usprof");
        await expect(scope(account)).toContainText("840 samples");
      } finally {
        await app.stop();
      }
    } finally {
      await account.close();
      await cloud.stop();
    }
  });
});

test("an upload from microscope web says why it failed", async ({ page }) => {
  const app = await localApp([HEAD], {
    env: { MICROSCOPE_SERVER: "http://127.0.0.1:9", MICROSCOPE_TOKEN: "msu_nope" },
  });
  try {
    await page.goto(app.control);
    await fileMenu(page).click();
    await page.getByRole("menuitem", { name: "Upload to microscope.dev…" }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByRole("button", { name: "Upload", exact: true }).click();
    await expect(dialog.getByRole("alert")).toContainText("Could not upload");
    await expectAccessible(page);
  } finally {
    await app.stop();
  }
});
