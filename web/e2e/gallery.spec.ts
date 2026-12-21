import { readFile } from "node:fs/promises";

import { expect, signedIn, test } from "./accounts";
import { skipServices } from "./support";

test.skip(skipServices, "Gallery navigation from cloud Home requires services");

test("browse built-ins, try a budget and return to the filtered gallery", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app`);
  await page.getByRole("link", { name: "Visualizers" }).click();
  const next = page.getByRole("button", { name: "Next", exact: true });
  await expect(page.getByText("1–9 of 18")).toBeVisible();
  await next.click();
  await expect(page.getByText("10–18 of 18")).toBeVisible();
  await expect(next).toBeDisabled();
  await expect(page.getByRole("link", { name: "Waterfall" })).toBeVisible();
  const category = page.getByRole("combobox", { name: "Category" });
  const search = page.getByRole("searchbox", { name: "Search visualizers" });
  await category.selectOption("Trends");
  await search.fill("budget");
  await expect(page.getByRole("link", { name: "Waterfall" })).toHaveCount(0);
  await page.getByRole("link", { name: "Latency budget" }).click();
  await expect(page.getByText("4 over 200 ms", { exact: true })).toBeVisible();
  await page.getByRole("slider").press("End");
  await expect(page.getByText("0 over 500 ms", { exact: true })).toBeVisible();
  await page.getByRole("tab", { name: "Data" }).click();
  await expect(page.locator("tbody tr")).toHaveCount(16);
  await expect(page.getByText(/SELECT time_bucket/u)).toBeVisible();
  await page.getByRole("tab", { name: "Source" }).click();
  const source = page.getByRole("tabpanel").locator("pre");
  await expect(source).toContainText("globalThis.microscope.draw");
  const download = page.waitForEvent("download");
  await page.getByRole("link", { name: "Download latency.js" }).click();
  expect(await readFile(await (await download).path(), "utf8")).toBe(await source.textContent());
  await page.getByRole("tab", { name: "Overview" }).click();
  await expect(page.getByRole("slider")).toHaveValue("500");
  await page.getByRole("link", { name: /Back to gallery/u }).click();
  await expect(search).toHaveValue("budget");
  await expect(category).toHaveValue("Trends");
  await page.getByRole("combobox", { name: "Example scenario" }).selectOption("Steady traffic");
  await page.getByRole("link", { name: "Latency budget" }).click();
  await expect(page.getByText("0 over 200 ms", { exact: true })).toBeVisible();
});
