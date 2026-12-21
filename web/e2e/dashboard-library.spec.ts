import { readFile } from "node:fs/promises";

import type { Page } from "@playwright/test";

import {
  capture,
  createProject,
  drop,
  expect,
  signUp,
  skipServices,
  test,
  uploadCapture,
} from "./support";

const HEAD = capture("shop-head.usprof");
const BASE = capture("shop-base.usprof");

const captures = (page: Page) => page.getByRole("list", { name: "Uploaded captures" });

test.describe("dashboard library", () => {
  test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

  test("lists uploaded captures, switches owners, and reports missing owners", async ({
    page,
    cloud,
  }) => {
    await signUp(page, cloud.origin);
    await page.goto(`${cloud.origin}/app/dashboards/captures`);
    await expect(page.getByText("No uploaded captures")).toBeVisible();

    await createProject(page, cloud.origin);
    const id = await uploadCapture(page, cloud.origin, HEAD);
    await page.reload();
    await expect(captures(page).getByRole("listitem")).toHaveCount(1);
    const link = captures(page).getByRole("link", { name: "shop-head.usprof" });
    await expect(link).toHaveAttribute("href", `/app/dashboards/captures/${id}`);

    const name = `Hub ${id}`;
    const made = await page.request.post(`${cloud.origin}/api/orgs`, { data: { name } });
    expect(made.status(), await made.text()).toBe(201);
    await page.reload();
    await page.getByLabel("Organization", { exact: true }).selectOption({ label: name });
    await expect(page.getByText("No uploaded captures")).toBeVisible();
    await page.goBack();
    await expect(link).toBeVisible();

    await link.click();
    await expect(page).toHaveURL(`${cloud.origin}/app/dashboards/captures/${id}`);
    await expect(
      page.getByRole("region", { name: "Inclusive CPU" }).getByRole("listbox"),
    ).toBeVisible();

    await page.goto(`${cloud.origin}/app/dashboards?owner=999999999`);
    await expect(page.getByText("You are not in this organization")).toBeVisible();
  });

  test("two dropped .usprof files open compared in the browser without uploading", async ({
    page,
    cloud,
  }) => {
    await signUp(page, cloud.origin);
    await page.goto(`${cloud.origin}/app/dashboards/captures`);
    const uploads: string[] = [];
    page.on("request", (request) => {
      if (request.url().includes("/api/captures/v1/")) {
        uploads.push(request.url());
      }
    });
    await drop(
      page,
      [
        { name: "shop-base.usprof", bytes: await readFile(BASE), lastModified: 1_000 },
        { name: "shop-head.usprof", bytes: await readFile(HEAD), lastModified: 2_000 },
      ],
      "[data-dropzone]",
    );
    await expect(page).toHaveURL(`${cloud.origin}/app/dashboards/local`);
    const comparison = "shop-base.usprof → shop-head.usprof";
    const trail = page.getByRole("navigation", { name: "Breadcrumb" });
    await expect(trail.locator('[aria-current="page"]')).toHaveText(comparison);
    await expect(page.getByRole("main").getByText(comparison)).toBeVisible();
    await expect(
      page.getByRole("region", { name: "Change by stack" }).getByRole("listbox"),
    ).toBeVisible();
    expect(uploads).toStrictEqual([]);
    await trail.getByRole("link", { name: "Captures" }).click();
    await expect(page).toHaveURL(`${cloud.origin}/app/dashboards/captures`);
  });
});
