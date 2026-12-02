import { mkdir, writeFile } from "node:fs/promises";
import * as path from "node:path";

import type { Page, TestInfo } from "@playwright/test";

import { expect, type LocalApp, localApp, root } from "./support";

export const fixture = (name: string) => path.join(root, "build", "test-programs", name);
export const fixtureViews = (dir: string) => path.join(root, "tests", "fixtures", dir);

export const toolbar = (page: Page) => page.getByRole("toolbar", { name: "Run controls" });
export const drawings = (page: Page) => page.getByRole("tabpanel", { name: "Drawings" });
export const card = (page: Page, label: string) =>
  page.getByRole("region", { name: `Drawing of ${label}`, exact: true });
export const picture = (page: Page, label: string) => card(page, label).locator("[data-picture]");

/** Runs microscope web on a program with a views directory, stopped at `where`, Drawings open. */
export async function stopAt(
  page: Page,
  program: string,
  views: string,
  where: string,
): Promise<LocalApp> {
  const app = await localApp(["--views", views, fixture(program)]);
  try {
    await page.goto(app.control);
    await page.getByRole("tab", { name: "Breakpoints" }).first().click();
    const breakIn = page.getByRole("textbox", { name: "Function to break in" });
    await breakIn.fill(where);
    await breakIn.press("Enter");
    await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText(where);
    await toolbar(page).getByRole("button", { name: "Start", exact: true }).click();
    await expect(page.locator("main output").first()).toContainText("Stopped");
    // A tablet shows two tab strips, each able to show any pane.
    await page.getByRole("tab", { name: "Drawings" }).first().click();
    return app;
  } catch (error) {
    await app.stop();
    throw error;
  }
}

/** A views directory of its own for one test, holding the given files. */
export async function viewsDir(info: TestInfo, files: Record<string, string>): Promise<string> {
  const directory = info.outputPath("views");
  await mkdir(directory, { recursive: true });
  for (const [name, text] of Object.entries(files)) {
    await writeFile(path.join(directory, name), text);
  }
  return directory;
}

/** A .views file that gives C's `struct life` the named drawings, each reading `fields`. */
export const lifeViews = (renderers: Record<string, string>) =>
  `microscope-views 1\nextend c life {\n${Object.entries(renderers)
    .map(([name, fields]) => `    visualize "${name}" {\n${fields}\n    }\n`)
    .join("")}}\n`;
