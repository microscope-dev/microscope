import { readFile } from "node:fs/promises";

import type { Page } from "@playwright/test";

import {
  capture,
  createProject,
  drop,
  expect,
  expectAccessible,
  expectNoHorizontalOverflow,
  signUp,
  skipServices,
  test,
  uploadCapture,
  VIEWPORTS,
} from "./support";

const HEAD = capture("shop-head.usprof");
const BASE = capture("shop-base.usprof");

const captures = (page: Page) => page.getByRole("list", { name: "Uploaded captures" });

test.describe("profiler hub", () => {
  test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

  test("lists the captures you uploaded and not someone else's", async ({
    page,
    browser,
    cloud,
  }) => {
    // Someone else uploads first, so a leak would show above ours.
    const other = await browser.newContext();
    try {
      const theirs = await other.newPage();
      await signUp(theirs, cloud.origin);
      await createProject(theirs, cloud.origin);
      await uploadCapture(theirs, cloud.origin, BASE);
    } finally {
      await other.close();
    }

    await page.setViewportSize(VIEWPORTS.desktop);
    await signUp(page, cloud.origin);
    await page.goto(`${cloud.origin}/app/profiler`);
    await expect(page.getByText("No uploaded captures")).toBeVisible();

    await createProject(page, cloud.origin);
    const id = await uploadCapture(page, cloud.origin, HEAD);
    await page.reload();
    await expect(captures(page).getByRole("listitem")).toHaveCount(1);
    const link = captures(page).getByRole("link", { name: "shop-head.usprof" });
    await expect(link).toHaveAttribute("href", `/app/profiler/captures/${id}`);
    await expect(captures(page)).not.toContainText("shop-base.usprof");
    await expectAccessible(page);

    await page.setViewportSize(VIEWPORTS.phone);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
    await page.setViewportSize(VIEWPORTS.desktop);

    // An org of yours with no captures lists none of your personal ones.
    const name = `Hub ${id}`;
    const made = await page.request.post(`${cloud.origin}/api/orgs`, { data: { name } });
    expect(made.status(), await made.text()).toBe(201);
    await page.reload();
    await page.getByLabel("Owner").selectOption({ label: name });
    await expect(page.getByText("No uploaded captures")).toBeVisible();
    await page.goBack();
    await expect(link).toBeVisible();

    await link.click();
    await expect(page).toHaveURL(`${cloud.origin}/app/profiler/captures/${id}`);
    await expect(page.getByRole("application", { name: /flamegraph/iu }).first()).toBeVisible();
  });

  test("a chosen .usprof opens in the browser without an upload", async ({ page, cloud }) => {
    await signUp(page, cloud.origin);
    await page.goto(`${cloud.origin}/app/profiler`);
    const uploads: string[] = [];
    page.on("request", (request) => {
      if (request.url().includes("/api/captures/v1/")) {
        uploads.push(request.url());
      }
    });
    await page.getByLabel("Choose capture files").setInputFiles(HEAD);
    await expect(page).toHaveURL(`${cloud.origin}/app/profiler/local`);
    await expect(page.getByRole("group", { name: "Capture scope" })).toContainText(
      "shop-head.usprof",
    );
    expect(uploads).toStrictEqual([]);
  });

  test("two dropped .usprof files open compared in the browser", async ({ page, cloud }) => {
    await signUp(page, cloud.origin);
    await page.goto(`${cloud.origin}/app/profiler`);
    await drop(
      page,
      [
        { name: "shop-base.usprof", bytes: await readFile(BASE), lastModified: 1_000 },
        { name: "shop-head.usprof", bytes: await readFile(HEAD), lastModified: 2_000 },
      ],
      "[data-dropzone]",
    );
    await expect(page).toHaveURL(`${cloud.origin}/app/profiler/local`);
    await expect(page.getByRole("group", { name: "Capture scope" })).toContainText(
      "shop-base.usprof→shop-head.usprof",
    );
  });

  test("opens on the owner last shown, and never shows one owner's lists as another's", async ({
    page,
    cloud,
  }) => {
    await signUp(page, cloud.origin);
    const name = `Owner ${Date.now()}`;
    const made = await page.request.post(`${cloud.origin}/api/orgs`, { data: { name } });
    expect(made.status(), await made.text()).toBe(201);
    const org = ((await made.json()) as { id: number }).id;
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${cloud.origin}/app/profiler`);
    await page.getByLabel("Owner").selectOption({ label: name });
    await expect(page).toHaveURL(`${cloud.origin}/app/profiler?owner=${org}`);

    // A bare link opens the owner last shown, until someone picks another.
    await page.goto(`${cloud.origin}/app/profiler`);
    await expect(page).toHaveURL(`${cloud.origin}/app/profiler?owner=${org}`);
    await expect(page.getByLabel("Owner")).toHaveValue(String(org));
    await page.getByLabel("Owner").selectOption("0");
    await expect(page).toHaveURL(`${cloud.origin}/app/profiler`);
    await page.goto(`${cloud.origin}/app/profiler`);
    await expect(page).toHaveURL(`${cloud.origin}/app/profiler`);

    // An org you are not in fails on its own; Back to it must not keep the last owner's lists.
    await page.goto(`${cloud.origin}/app/profiler?owner=999999999`);
    const failed = page.getByText("Could not load the dashboards");
    await expect(failed).toBeVisible();
    await page.getByLabel("Owner").selectOption({ label: name });
    const dashboards = page.getByRole("list", { name: "Dashboards" });
    await expect(dashboards).toBeVisible();
    await page.goBack();
    await expect(failed).toBeVisible();
    await expect(dashboards).toBeHidden();
  });

  test("someone signed out is sent to sign in", async ({ page, cloud }) => {
    await page.goto(`${cloud.origin}/app/profiler`);
    await expect(page).toHaveURL(/\/app\/login\?next=%2Fapp%2Fprofiler$/u);
  });
});
