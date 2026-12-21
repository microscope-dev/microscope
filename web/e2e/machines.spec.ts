import { hostname } from "node:os";

import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne, keyByApi, oneMachine, runAgent } from "./agents";
import { skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const search = (page: Page) => page.getByRole("searchbox", { name: "Search" });

const row = (page: Page, host: string) =>
  page.getByRole("grid", { name: "Machines" }).getByRole("row").filter({ hasText: host });

test("the fleet: a real agent shows online with its tags, and filters live in the URL", async ({
  page,
  auth,
}) => {
  const { org, node, agent, machine } = await fleetOfOne(page, auth);
  try {
    const host = hostname();
    const listUrl = `${auth.origin}/app/machines?owner=${org}`;
    await page.goto(listUrl);

    const status = page.getByRole("list", { name: "Status" });
    await expect(status.getByRole("button", { name: "1 Online" })).toBeVisible();
    const mine = row(page, host);
    await expect(mine).toContainText("Online");
    await expect(mine).toContainText("prod");
    await expect(mine).toContainText("cluster=lab-1");
    await expect(mine).toContainText(`node ${node}`);
    await expect(mine.getByRole("link", { name: host })).toHaveAttribute(
      "href",
      `/app/machines/${machine.id}`,
    );

    await status.getByRole("button", { name: "1 Online" }).click();
    await expect(page).toHaveURL(`${listUrl}&state=live`);
    await page.getByLabel("Add tag filter").selectOption("cluster=lab-1");
    await expect(page).toHaveURL(/[?&]tag=cluster%3Alab-1(&|$)/u);

    await search(page).fill(node);
    await expect(page).toHaveURL(new RegExp(`[?&]q=${node}(&|$)`, "u"));
    await page.getByRole("columnheader", { name: "Host" }).getByRole("button").click();
    await expect(page).toHaveURL(/[?&]sort=host%3Aasc(&|$)/u);

    await page.reload();
    await expect(search(page)).toHaveValue(node);
    await expect(page.getByRole("button", { name: "Remove filter cluster=lab-1" })).toBeVisible();
    await expect(mine).toBeVisible();

    const filtered = page.url();
    await mine.getByRole("link", { name: host }).click();
    const parent = page
      .getByRole("navigation", { name: "Breadcrumb" })
      .getByRole("link", { name: "Machines" });
    await expect(parent).toHaveAttribute("href", "/app/machines");
    await page.goBack();
    await expect(page).toHaveURL(filtered);
    await expect(search(page)).toHaveValue(node);
    await page.goForward();
    await parent.click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines`);
    await expect(search(page)).toHaveValue("");
    await expect(mine).toBeVisible();
    await search(page).fill(unique("nothing-"));
    await expect(page.getByText("No machines match")).toBeVisible();
  } finally {
    await agent.stop();
  }
});

test("a personal machine opens its own live fleet without a team ID", async ({ page, auth }) => {
  await signedIn(page, auth);
  const key = await keyByApi(page, auth, null);
  const agent = await runAgent(key.enroll);
  try {
    const machine = await oneMachine(page, auth, null, agent);
    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    const trail = page.getByRole("navigation", { name: "Breadcrumb" });
    await expect(trail.getByRole("link", { name: "Machines" })).toHaveAttribute(
      "href",
      "/app/machines",
    );
    await page.getByRole("link", { name: "Open in Dashboards" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/dashboards/live?machine=${machine.id}`);
    await expect(trail.locator('[aria-current="page"]')).toHaveText("Live fleet");
  } finally {
    await agent.stop();
  }
});

test("the fleet: empty state and an org you are not in", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/machines`);
  await expect(page.getByText("No machines yet")).toBeVisible();
  await expect(page.getByRole("link", { name: "Add a machine" }).last()).toHaveAttribute(
    "href",
    "/app/machines/add",
  );

  await page.goto(`${auth.origin}/app/machines?owner=999999999`);
  await expect(page.getByText("You are not in this organization")).toBeVisible();
  await page.getByRole("link", { name: "See your own machines" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/machines`);
  await expect(page.getByText("No machines yet")).toBeVisible();
});
