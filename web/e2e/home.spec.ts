import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne } from "./agents";
import { skipServices } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const visitRecorded = (page: Page) =>
  page.waitForResponse(
    (response) =>
      response.url().endsWith("/api/users/me/visits") && response.request().method() === "POST",
  );

test("a new account can get started without an organization picker", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app`);
  await expect(page.getByRole("heading", { name: "Recent", level: 1 })).toBeVisible();
  await expect(page.getByText("No recent activity")).toBeVisible();
  await expect(page.getByRole("combobox", { name: "Organization" })).toHaveCount(0);
  await expect(page.getByRole("link", { name: "Add a machine" })).toHaveAttribute(
    "href",
    "/app/machines/add",
  );
  await page.getByRole("link", { name: "Open a capture" }).click();
  await expect(page.locator("[data-dropzone]")).toBeVisible();
  await page.getByRole("link", { name: "Investigations", exact: true }).click();
  await expect(page.getByText(/No investigations yet/u)).toBeVisible();
  await expect(page.getByRole("link", { name: "Explore the live fleet" })).toHaveAttribute(
    "href",
    "/app/dashboards/live",
  );
  await page.getByRole("link", { name: "Dashboards", exact: true }).click();
  await expect(page.getByRole("link", { name: /Service health/u })).toBeVisible();
  await expect(page.locator("[data-dropzone]")).toHaveCount(0);
});

test("the organization follows the sidebar and Recent opens an unpinned investigation directly", async ({
  page,
  auth,
}) => {
  test.setTimeout(30_000);
  const { agent, machine, org } = await fleetOfOne(page, auth);
  try {
    await page.goto(`${auth.origin}/app`);
    const owner = page.getByRole("combobox", { name: "Organization", exact: true });
    const nav = page.getByRole("navigation", { name: "Home sections" });
    const live = nav.getByRole("link", { name: "Explore the live fleet" });
    await expect(page.getByRole("complementary").getByText("Home", { exact: true })).toHaveCount(0);
    await owner.selectOption(String(org));
    await expect(live).toHaveAttribute("href", `/app/dashboards/live?org=${org}`);
    for (const name of ["Dashboards", "Investigations", "Captures", "Machines"]) {
      await nav.getByRole("link", { name, exact: true }).click();
      await expect(page.getByRole("heading", { name, level: 1 })).toBeVisible();
      await expect(owner).toHaveValue(String(org));
      await expect(live).toHaveAttribute("href", `/app/dashboards/live?org=${org}`);
    }
    await expect(page.getByRole("link", { name: machine.hostname })).toBeVisible();
    await nav.getByRole("link", { name: "Investigations" }).click();
    let recorded = visitRecorded(page);
    await page.getByRole("link", { name: "Explore the live fleet" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/dashboards/live?org=${org}`);
    expect((await recorded).status()).toBe(204);
    recorded = visitRecorded(page);
    await page.getByRole("button", { name: "Save investigation…" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "Save investigation" }).click();
    expect((await recorded).status()).toBe(204);
    const url = page.url();
    const title = `Investigation ${url.split("/").at(-1)}`;
    await page.getByRole("link", { name: "Investigations", exact: true }).click();
    await expect(page.getByRole("link", { name: title })).toBeVisible();
    await nav.getByRole("link", { name: "Recent" }).click();
    const recent = page.getByRole("list", { name: "Recent" });
    await expect(recent.getByRole("listitem").first()).toContainText(title);
    await expect(page.getByText("Type", { exact: true })).toHaveCount(0);
    const investigation = recent.getByRole("link", { name: title });
    await expect(investigation).toHaveAccessibleDescription("Investigation");
    await expect(investigation.locator("svg")).toBeVisible();
    await expect(recent.getByRole("link", { name: "Whole fleet" })).toHaveAccessibleDescription(
      "Live fleet",
    );
    await owner.selectOption("0");
    await expect(page.getByText("No recent activity")).toBeVisible();
    await page.goBack();
    await page.getByRole("searchbox", { name: "Search" }).fill(title);
    await expect(recent.getByRole("listitem")).toHaveCount(1);
    await recent.getByRole("link", { name: title }).click();
    await expect(page).toHaveURL(url);
    await expect(page.locator("[data-saved=session]")).toContainText(title);
  } finally {
    await agent.stop();
  }
});
