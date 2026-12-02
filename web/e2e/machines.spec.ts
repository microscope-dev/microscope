import { hostname } from "node:os";

import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne } from "./agents";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const CAPABILITY_LABEL: Record<string, string> = {
  bpf: "BPF",
  perfmon: "PERFMON",
  sys_ptrace: "SYS_PTRACE",
  sys_admin: "SYS_ADMIN",
};

const search = (page: Page) => page.getByRole("searchbox", { name: "Search" });

const row = (page: Page, host: string) =>
  page.getByRole("grid", { name: "Machines" }).getByRole("row").filter({ hasText: host });

test("the fleet: a real agent shows online with its tags, and filters live in the URL", async ({
  page,
  auth,
}) => {
  await page.setViewportSize(VIEWPORTS.desktop);
  const { org, node, agent, machine } = await fleetOfOne(page, auth);
  try {
    const host = hostname();
    expect(machine.hostname).toBe(host);
    const listUrl = `${auth.origin}/app/machines?owner=${org}`;
    await page.goto(listUrl);

    const status = page.getByRole("list", { name: "Status" });
    await expect(status.getByRole("button", { name: "1 Online" })).toBeVisible();
    await expect(status.getByRole("button", { name: "0 Stale" })).toBeVisible();
    await expect(status.getByRole("button", { name: "0 Revoked" })).toBeVisible();
    await expect(status.getByRole("button", { name: "1 All" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );

    const mine = row(page, host);
    await expect(mine).toContainText("Online");
    await expect(mine).toContainText("prod");
    await expect(mine).toContainText("cluster=lab-1");
    await expect(mine).toContainText("team=search");
    await expect(mine).toContainText(`node ${node}`);
    const has = Object.keys(CAPABILITY_LABEL).filter((each) =>
      (machine.capabilities ?? []).includes(each),
    );
    // An agent with no capabilities says none, not a blank that reads as missing data.
    await expect(mine.getByRole("gridcell").nth(6)).toHaveText(
      has.length === 0 ? "none" : has.map((each) => CAPABILITY_LABEL[each]).join(" "),
    );
    await expect(mine.getByRole("link", { name: host })).toHaveAttribute(
      "href",
      `/app/machines/${machine.id}`,
    );
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);

    // Status: Online on, then a capability the agent lacks hides it.
    await status.getByRole("button", { name: "1 Online" }).click();
    await expect(page).toHaveURL(`${listUrl}&state=live`);
    await expect(mine).toBeVisible();
    const lacking = Object.keys(CAPABILITY_LABEL).find(
      (each) => !(machine.capabilities ?? []).includes(each),
    );
    expect(lacking, "the agent has every capability; run the tests unprivileged").toBeDefined();
    await page
      .getByRole("button", { name: `Filter capability=${CAPABILITY_LABEL[lacking ?? ""]}` })
      .click();
    await expect(page).toHaveURL(new RegExp(`[?&]cap=${lacking}(&|$)`, "u"));
    await expect(page.getByText("No machines match")).toBeVisible();

    // Back undoes one filter at a time.
    await page.goBack();
    await expect(page).toHaveURL(`${listUrl}&state=live`);
    await expect(mine).toBeVisible();
    await page.goBack();
    await expect(page).toHaveURL(listUrl);
    await page.goForward();
    await expect(status.getByRole("button", { name: "1 Online" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );

    // A tag filter picked from the fleet's own tags.
    await page.getByLabel("Add tag filter").selectOption("cluster=lab-1");
    await expect(page).toHaveURL(/[?&]tag=cluster%3Alab-1(&|$)/u);
    await expect(page.getByRole("button", { name: "Remove filter cluster=lab-1" })).toBeVisible();
    await expect(mine).toBeVisible();

    // Search finds it by its Kubernetes node.
    await search(page).fill(node);
    await expect(page).toHaveURL(new RegExp(`[?&]q=${node}(&|$)`, "u"));
    await expect(mine).toBeVisible();
    await page.getByRole("columnheader", { name: "Host" }).getByRole("button").click();
    await expect(page).toHaveURL(/[?&]sort=host%3Aasc(&|$)/u);

    await search(page).fill(unique("nothing-"));
    await expect(page.getByText("No machines match")).toBeVisible();
    // Typing replaces the current history entry, so Back skips every keystroke and lands on
    // the entry before the sort, which kept the earlier search.
    await page.goBack();
    await expect(search(page)).toHaveValue(node);
    await expect(page.getByRole("columnheader", { name: "Host" })).not.toHaveAttribute("aria-sort");
    await expect(mine).toBeVisible();

    // A reload restores the view from the URL alone.
    await page.getByRole("columnheader", { name: "Host" }).getByRole("button").click();
    await page.reload();
    await expect(search(page)).toHaveValue(node);
    await expect(page.getByRole("button", { name: "Remove filter cluster=lab-1" })).toBeVisible();
    await expect(page.getByRole("columnheader", { name: "Host" })).toHaveAttribute(
      "aria-sort",
      "ascending",
    );
    await expect(mine).toBeVisible();

    // Another owner: tags belong to the old one, so they go; the search and sort stay.
    const params = () => Object.fromEntries(new URL(page.url()).searchParams);
    const kept = { q: node, state: "live", sort: "host:asc" };
    const owner = page.getByLabel("Owner");
    await owner.selectOption("0");
    await expect.poll(params).toEqual(kept);
    await expect(page.getByText("No machines match")).toBeVisible();
    await owner.selectOption(String(org));
    await expect.poll(params).toEqual({ ...kept, owner: String(org) });
    await expect(mine).toBeVisible();
    await expect(page.getByRole("group", { name: "Filters" })).toBeHidden();
  } finally {
    await agent.stop();
  }
});

test("the fleet on a phone: one card per machine, nothing scrolls sideways", async ({
  page,
  auth,
}) => {
  const { org, node, agent, machine } = await fleetOfOne(page, auth);
  try {
    await page.setViewportSize(VIEWPORTS.phone);
    await page.goto(`${auth.origin}/app/machines?owner=${org}&state=live`);
    // Each card holds a list of capability badges, so count the cards by their links.
    const cards = page
      .getByRole("list", { name: "Machines" })
      .getByRole("listitem")
      .filter({ has: page.getByRole("link") });
    await expect(cards).toHaveCount(1);
    await expect(cards).toContainText("Online");
    await expect(cards).toContainText(`node ${node}`);
    await expect(cards.getByRole("link", { name: machine.hostname })).toBeVisible();
    await expect(page.getByRole("grid", { name: "Machines" })).toBeHidden();
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);

    await cards.getByRole("link", { name: machine.hostname }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines/${machine.id}`);
  } finally {
    await agent.stop();
  }
});

test("the fleet: no machines yet, and an org you are not in", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/machines`);
  await expect(page.getByText("No machines yet")).toBeVisible();
  await expect(page.getByRole("link", { name: "Add a machine" }).last()).toHaveAttribute(
    "href",
    "/app/machines/add",
  );
  await expect(page.getByLabel("Owner")).toHaveValue("0");

  await page.goto(`${auth.origin}/app/machines?owner=999999999`);
  const gone = page.getByText("You are not in this organization");
  await expect(gone).toBeVisible();
  await expect(page.getByRole("alert")).toBeHidden();
  // The picker names the org rather than claiming Personal, so Personal is a change.
  await expect(page.getByLabel("Owner")).toHaveValue("999999999");
  await page.getByLabel("Owner").selectOption("0");
  await expect(page).toHaveURL(`${auth.origin}/app/machines`);
  await expect(page.getByText("No machines yet")).toBeVisible();
  // Your own fleet loaded last; its counts must not stand in for the org you are not in.
  await page.goBack();
  await expect(gone).toBeVisible();
  await expect(page.getByRole("list", { name: "Status" })).toBeHidden();
  await page.getByRole("link", { name: "See your own machines" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/machines`);
  await expect(page.getByText("No machines yet")).toBeVisible();
});

test("the fleet: signed out goes to sign in and back", async ({ page, auth }) => {
  await page.goto(`${auth.origin}/app/machines?state=live`);
  await expect(page).toHaveURL(
    `${auth.origin}/app/login?next=${encodeURIComponent("/app/machines?state=live")}`,
  );
});
