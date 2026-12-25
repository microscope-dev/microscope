import type { Page } from "@playwright/test";

import {
  capture,
  cliToken,
  cloudApp,
  createProject,
  expect,
  localApp,
  signUp,
  skipServices,
  test,
  uploadCapture,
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

  test("an uploaded capture's investigation returns to all investigations", async ({
    page,
    cloud,
  }) => {
    await signUp(page, cloud.origin);
    await createProject(page, cloud.origin);
    await uploadCapture(page, cloud.origin, HEAD);
    const list = `${cloud.origin}/app/dashboards/sessions`;
    await page.goto(list);
    const row = page.getByRole("list", { name: "Investigations" }).getByRole("link");
    await row.click();
    await expect(page.getByRole("heading", { name: "shop-head.usprof" })).toBeVisible();
    await expect(page.getByRole("main")).toContainText("shop-head.usprof");
    const captured = page.getByRole("region", { name: "Captured CPU" });
    await expect(captured).toBeVisible();
    await expect(captured.locator("header small")).toHaveText(/^[1-9]\d* frames/u);
    await expect(captured).not.toContainText("No data in this selection");
    await expect(page.getByRole("button", { name: /^(Move|Resize) panel:/u })).toHaveCount(0);
    const detail = page.url();
    await page
      .getByRole("navigation", { name: "Breadcrumb" })
      .getByRole("link", { name: "Investigations" })
      .click();
    await expect(page).toHaveURL(list);
    await row.click();
    await expect(page).toHaveURL(detail);
  });

  test("open in the browser and on services alike", async ({ page, cloud }) => {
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
    await expect(
      page
        .getByRole("navigation", { name: "Breadcrumb" })
        .getByRole("link", { name: "Captures", exact: true }),
    ).toHaveAttribute("href", "/app/dashboards/captures");
    const browserView = await snapshot(page);
    expect(downloads).toHaveLength(1);
    expect(queries).toHaveLength(0);

    // A capture larger than the browser budget stays on the server.
    await page.route("**/download", (route) =>
      route.fulfill({ headers: { "content-length": "2000000000" }, body: "" }),
    );
    await page.goto(`${cloud.origin}/app/dashboards/captures/${id}?owner=999999999`);
    expect(await snapshot(page)).toEqual(browserView);
    expect(queries.length).toBeGreaterThan(0);
    await page
      .getByRole("navigation", { name: "Breadcrumb" })
      .getByRole("link", { name: "Captures" })
      .click();
    await expect(page).toHaveURL(`${cloud.origin}/app/dashboards/captures`);
  });

  test("microscope web uploads a capture it was started with", async ({ page, browser }) => {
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
        await page.goto(app.control);
        await page.getByRole("button", { name: "Upload" }).click();
        const dialog = page.getByRole("dialog", { name: "Upload shop-head.usprof" });
        await dialog.getByRole("button", { name: "Upload", exact: true }).click();
        await expect(dialog.getByRole("status")).toContainText("Uploaded to");
        const href =
          (await dialog
            .getByRole("link", { name: "Open it on microscope.dev" })
            .getAttribute("href")) ?? "";
        expect(href).toMatch(new RegExp(`^${cloud.origin}/app/dashboards/captures/\\d+$`, "u"));

        await account.goto(href);
        await expect(scope(account).getByRole("listbox")).toBeVisible();
        await expect(scope(account).locator("header small")).toHaveText(/^[1-9]\d* frames/u);
        await expect(
          account.getByRole("main").getByText("shop-head.usprof", { exact: true }),
        ).toBeVisible();
        await expect(account.getByRole("heading", { level: 1 })).toHaveText("shop-head.usprof");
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
  } finally {
    await app.stop();
  }
});
