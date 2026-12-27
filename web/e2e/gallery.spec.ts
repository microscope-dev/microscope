import { readFile } from "node:fs/promises";

import { encodeSimpleAnswer, staticVisualizerWasm } from "../test/wasm-fixtures";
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
  await expect(page.getByText("1–12 of 18")).toBeVisible();
  await next.click();
  await expect(page.getByText("13–18 of 18")).toBeVisible();
  await expect(next).toBeDisabled();
  await expect(page.getByRole("link", { name: "Breakdown" })).toBeVisible();
  const category = page.getByRole("combobox", { name: "Category" });
  const search = page.getByRole("searchbox", { name: "Search visualizers" });
  await category.selectOption("Trends");
  await search.fill("budget");
  await expect(page.getByRole("link", { name: "Breakdown" })).toHaveCount(0);
  await page.getByRole("link", { name: "Latency budget" }).click();
  await expect(page.getByText("4 over 200 ms", { exact: true })).toBeVisible();
  await page.getByRole("slider").press("End");
  await expect(page.getByText("0 over 500 ms", { exact: true })).toBeVisible();
  await page.getByRole("tab", { name: "Data" }).click();
  await expect(page.locator("tbody tr")).toHaveCount(16);
  await expect(page.getByText(/SELECT time_bucket/u)).toBeVisible();
  await page.getByRole("tab", { name: "Source" }).click();
  const source = page.getByRole("tabpanel").locator("pre");
  await expect(source).toContainText("pub fn draw");
  const download = page.waitForEvent("download");
  await page.getByRole("link", { name: "Download latency_budget.rs" }).click();
  expect(await readFile(await (await download).path(), "utf8")).toBe(await source.textContent());
  await page.getByRole("tab", { name: "Overview" }).click();
  await expect(page.getByRole("slider")).toHaveValue("500");
  await page.getByRole("navigation", { name: "Breadcrumb" }).getByRole("link").click();
  await expect(search).toHaveValue("budget");
  await expect(category).toHaveValue("Trends");
  await page.getByRole("combobox", { name: "Example scenario" }).selectOption("Steady traffic");
  await page.getByRole("link", { name: "Latency budget" }).click();
  await expect(page.getByText("0 over 200 ms", { exact: true })).toBeVisible();
});

test("a watched Wasm visualizer follows the tab from the gallery to the panel editor", async ({
  page,
  auth,
}) => {
  const wasm = staticVisualizerWasm(
    "team/latency-budget",
    encodeSimpleAnswer({ width: 400, height: 120, caption: "0 over 500 ms" }),
  );
  await page.addInitScript(
    (bytes) => {
      const buf = new Uint8Array(bytes);
      Object.defineProperty(window, "showDirectoryPicker", {
        value: () => ({
          name: "views",
          values: () => [
            { kind: "file", name: "budget.wasm", getFile: () => new File([buf], "budget.wasm") },
          ],
        }),
      });
    },
    [...wasm],
  );
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/visualizers`);
  await page.getByRole("button", { name: "Load visualizers" }).click();
  const card = page.getByRole("link", { name: /team\/latency-budget/u });
  await expect(card).toContainText("Custom");
  const origin = page.getByRole("combobox", { name: "Origin" });
  await origin.selectOption("Built-in");
  await expect(card).toHaveCount(0);
  await origin.selectOption("Custom");
  await expect(page.getByRole("link", { name: /^Latency budget/u })).toHaveCount(0);
  await card.click();
  await expect(page.getByText("0 over 500 ms", { exact: true })).toBeVisible();
  await page.getByRole("tab", { name: "Source" }).click();
  await expect(page.getByRole("tabpanel")).toContainText("budget.wasm");
  await page.getByRole("navigation", { name: "Breadcrumb" }).getByRole("link").click();
  await expect(origin).toHaveValue("Custom");
  await page.getByRole("link", { name: "Dashboards", exact: true }).click();
  await page.getByRole("link", { name: /Service health/u }).click();
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await page.getByRole("button", { name: /Add panel/u }).click();
  await expect(page.getByRole("radio", { name: /team\/latency-budget/u })).toHaveCount(1);
  await page.keyboard.press("Escape");
  await page.goBack();
  await page.getByRole("link", { name: "Visualizers", exact: true }).click();
  await page.getByRole("button", { name: "Stop watching" }).click();
  await expect(card).toHaveCount(0);
});

test("browsers without folder access can load individual Wasm files for this tab", async ({
  page,
  auth,
}) => {
  const wasm = staticVisualizerWasm(
    "team/latency-budget",
    encodeSimpleAnswer({ width: 400, height: 120, caption: "4 over 200 ms" }),
  );
  await page.addInitScript(() => {
    Object.defineProperty(window, "showDirectoryPicker", { value: undefined });
  });
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/visualizers`);
  const chooser = page.waitForEvent("filechooser");
  await page.getByRole("button", { name: "Load visualizers" }).click();
  await (
    await chooser
  ).setFiles({
    name: "budget.wasm",
    mimeType: "application/wasm",
    buffer: Buffer.from(wasm),
  });
  await page.getByRole("link", { name: /team\/latency-budget/u }).click();
  await expect(page.getByText("4 over 200 ms", { exact: true })).toBeVisible();
  await page.reload();
  await expect(page.getByRole("heading", { name: "Visualizer not loaded" })).toBeVisible();
});
