import * as path from "node:path";

import { expect, expectAccessible, localApp, root, test } from "./support";

const fixture = (name: string) => path.join(root, "build", "test-programs", name);

test.describe("microscope web", () => {
  test("a link signs the page in and the address bar loses its token", async ({ page, local }) => {
    await page.goto(local.control);
    await expect(page).toHaveURL(`${local.origin}/app/debug/start`);
    await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();
    const cookies = await page.context().cookies();
    expect(cookies.map(({ name, httpOnly, sameSite }) => ({ name, httpOnly, sameSite }))).toEqual([
      { name: `microscope-${new URL(local.origin).port}`, httpOnly: true, sameSite: "Strict" },
    ]);
  });

  test("a page with no link cannot reach the session", async ({ page, local }) => {
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(page.getByRole("alert")).toContainText("Open the link microscope web printed");
  });

  test("a viewer joins a launched program, and both see who is here", async ({ page, browser }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await page.goto(app.control);
      await expect(page).toHaveURL(`${app.origin}/app/debug/s/local`);
      const bar = page.locator("main output").first();
      await expect(bar).toHaveText(/Program loaded, not started.*Only you/u);

      const other = await browser.newContext();
      const viewer = await other.newPage();
      await viewer.goto(app.view);
      await expect(viewer.getByText("View only")).toBeVisible();
      await expect(viewer.getByText("2 people watching")).toBeVisible();
      await expect(page.getByText("2 people watching")).toBeVisible();
      await expect(page.getByText(/Viewer \d+ joined/u)).toBeVisible();
      await expectAccessible(page);

      await other.close();
      await expect(page.getByText("Only you")).toBeVisible();
    } finally {
      await app.stop();
    }
  });

  test("when microscope web stops the page says so and tries again", async ({ page, local }) => {
    await page.goto(local.control);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(page.locator("main output").first()).toContainText("No program loaded");
    await local.stop();
    expect(local.running()).toBe(false);
    await expect(page.getByText(/Connection lost\. Reconnecting/u)).toBeVisible();
    await expectAccessible(page);
  });
});
