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

const scope = (page: Page) => page.getByRole("region", { name: "Inclusive CPU" });
async function snapshot(page: Page) {
  const box = page.getByRole("region", { name: "Self CPU" }).getByRole("listbox");
  await box.press("Home");
  await box.press("Enter");
  const detail = page.getByRole("region", { name: "Profile details" });
  await expect(detail).toContainText("Inclusive");
  return {
    cost: await box.getByRole("option").innerText(),
    stack: await detail.getByRole("list", { name: "Selected stack" }).innerText(),
    frames: await scope(page).locator("header small").innerText(),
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

    await page.goto(`${cloud.origin}/app/dashboards/captures/${id}`);
    const browserView = await snapshot(page);
    expect(downloads).toHaveLength(1);
    expect(queries).toHaveLength(0);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
    // A capture larger than the browser budget must stay on the server.
    await page.route("**/download", (route) =>
      route.fulfill({ headers: { "content-length": "2000000000" }, body: "" }),
    );
    await page.reload();
    expect(await snapshot(page)).toEqual(browserView);
    expect(queries.length).toBeGreaterThan(0);
  });

  test("only project readers can open a capture", async ({ page, browser, cloud }) => {
    await signUp(page, cloud.origin);
    await createProject(page, cloud.origin);
    const id = await uploadCapture(page, cloud.origin, HEAD);

    // Someone outside the project gets the same answer as for a capture that does not exist.
    const stranger = await browser.newPage();
    try {
      await signUp(stranger, cloud.origin);
      await stranger.goto(`${cloud.origin}/app/dashboards/captures/${id}`);
      await expect(stranger.getByRole("alert")).toContainText(
        "No capture has this link, or you cannot read its project.",
      );
      await expect(scope(stranger)).toHaveCount(0);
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
      await nobody.goto(`${cloud.origin}/app/dashboards/captures/${id}`);
      await expect(nobody).toHaveURL(/login\?next=/u);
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
        await expect(scope(page).getByRole("listbox")).toBeVisible();
        await expect(page.getByRole("button", { name: /^Upload/u })).toHaveCount(0);
        const refused = await page.request.post(`${app.origin}/api/captures/0/upload`, {
          data: { project: "" },
          headers: { origin: app.origin },
        });
        expect(refused.status()).toBe(403);

        await page.goto(app.control);
        await page.getByRole("button", { name: "Upload" }).click();
        const dialog = page.getByRole("dialog", { name: "Upload shop-head.usprof" });
        await expectAccessible(page);
        await dialog.getByRole("button", { name: "Upload", exact: true }).click();
        await expect(dialog.getByRole("status")).toContainText("Uploaded to");
        const link = dialog.getByRole("link", { name: "Open it on microscope.dev" });
        const href = (await link.getAttribute("href")) ?? "";
        expect(href).toMatch(new RegExp(`^${cloud.origin}/app/dashboards/captures/\\d+$`, "u"));

        await account.goto(href);
        await expect(scope(account).getByRole("listbox")).toBeVisible();
        await expect(account.getByText("shop-head.usprof", { exact: true })).toBeVisible();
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
    await page.getByRole("button", { name: "Upload" }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByRole("button", { name: "Upload", exact: true }).click();
    await expect(dialog.getByRole("alert")).toContainText("Could not upload");
    await expectAccessible(page);
  } finally {
    await app.stop();
  }
});
