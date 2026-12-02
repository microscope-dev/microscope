import { hostname } from "node:os";

import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { fleetOfOne, oneMachine, runAgent } from "./agents";
import { join, orgByApi, someoneElse } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const COMMAND = /^MICROSCOPE_ENROLL='(http:\/\/mse_[a-z0-9]+@[^']+)' microscope agent run$/u;

/** The MICROSCOPE_ENROLL value out of the command the page shows. */
async function enrollFromPage(page: Page): Promise<string> {
  const command = (await page.getByLabel("Command", { exact: true }).textContent()) ?? "";
  const enroll = COMMAND.exec(command.trim())?.[1];
  expect(enroll, command).toBeDefined();
  return enroll ?? "";
}

async function ownedOrg(page: Page, app: AuthApp) {
  await signedIn(page, app);
  return orgByApi(page, app, unique("Fleet "));
}

test("add a machine: make a key, run the command, see it connect, revoke the key", async ({
  page,
  auth,
  browserName,
}) => {
  test.setTimeout(30_000);
  await page.setViewportSize(VIEWPORTS.desktop);
  const org = await ownedOrg(page, auth);
  await page.goto(`${auth.origin}/app/machines/add?owner=${org}`);
  const form = page.getByRole("form", { name: "New enrollment key" });
  await form.getByLabel("Environment").fill("staging");
  await form.getByLabel("Tags", { exact: true }).fill("team=payments");
  const keyName = unique("key ");
  await form.getByLabel("Key name").fill(keyName);
  await expectAccessible(page);
  await form.getByRole("button", { name: "Make key and show the command" }).click();

  const status = page.getByRole("region", { name: "Connection" }).getByRole("status");
  await expect(status).toHaveText("Waiting for the first heartbeat…");
  const enroll = await enrollFromPage(page);
  if (browserName === "chromium") {
    await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
    await page.getByRole("button", { name: "Copy command" }).click();
    await expect(page.getByText("Copied the command.")).toBeVisible();
    expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(
      `MICROSCOPE_ENROLL='${enroll}' microscope agent run`,
    );
  }
  await expectAccessible(page);
  await expectNoHorizontalOverflow(page);

  const agent = await runAgent(enroll);
  try {
    // The page notices by itself, without a reload.
    await expect(status).toHaveText(`Connected. ${hostname()} is online.`, { timeout: 10_000 });
    const enrolled = page.getByRole("list", { name: "Enrolled machines" });
    await expect(enrolled.getByRole("link", { name: hostname() })).toHaveAttribute(
      "href",
      /^\/app\/machines\/\d+$/u,
    );

    // The machine got the key's environment and tags.
    const machines = (await (
      await page.request.get(`${auth.origin}/api/fleet/machines?org=${org}&state=live`)
    ).json()) as { machines: { tags: Record<string, string> }[] };
    expect(machines.machines[0]?.tags).toEqual({ environment: "staging", team: "payments" });

    // Revoke the key; the machine it let in keeps running.
    await page.getByRole("link", { name: "Enrollment keys" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines/keys`);
    await page.getByLabel("Owner").selectOption({ value: String(org) });
    const row = page.getByRole("listitem", { name: keyName });
    await expect(row).toContainText("staging, team=payments");
    await expect(row).toContainText("1 use, 1 online of 1 enrolled");
    await row.getByRole("button", { name: `Revoke ${keyName}` }).click();
    const ask = page.getByRole("dialog", { name: `Revoke ${keyName}?` });
    await ask.getByRole("button", { name: "Revoke key" }).click();
    await expect(ask).toBeHidden();
    await expect(row).toContainText("revoked");
    await expect(row.getByRole("button", { name: `Revoke ${keyName}` })).toBeHidden();
    await page.reload();
    await expect(page.getByRole("listitem", { name: keyName })).toContainText("revoked");

    // A new machine cannot enroll with it any more.
    const late = await runAgent(enroll);
    try {
      await expect
        .poll(() => late.state(), { timeout: 10_000, message: late.log() })
        .toBe("blocked");
      expect(late.log()).toMatch(/enroll/iu);
    } finally {
      await late.stop();
    }
    expect(await agent.state()).toBe("enrolled");
  } finally {
    await agent.stop();
  }
});

test("enrollment keys: presets from the fleet, mistakes explained, revoke with its machines", async ({
  page,
  auth,
}) => {
  const { org, key, agent } = await fleetOfOne(page, auth);
  try {
    await page.goto(`${auth.origin}/app/machines/keys?owner=${org}`);
    const form = page.getByRole("form", { name: "New enrollment key" });

    // Tags the fleet already uses are one click away.
    await form.getByRole("button", { name: "Add tag cluster=lab-1" }).click();
    await form.getByRole("button", { name: "Add tag team=search" }).click();
    await expect(form.getByLabel("Tags", { exact: true })).toHaveValue(
      "cluster=lab-1, team=search",
    );
    await form.getByRole("button", { name: "Add tag cluster=lab-1" }).click();
    await expect(form.getByLabel("Tags", { exact: true })).toHaveValue(
      "cluster=lab-1, team=search",
    );

    await form.getByLabel("Tags", { exact: true }).fill("team");
    await form.getByRole("button", { name: "Make key" }).click();
    await expect(form.getByRole("alert")).toHaveText(
      'Write tags as key=value pairs split by commas, not "team".',
    );
    await form.getByLabel("Tags", { exact: true }).fill("environment=prod");
    await form.getByRole("button", { name: "Make key" }).click();
    await expect(form.getByRole("alert")).toHaveText(
      "Pick the environment above instead of as a tag.",
    );

    // services refuses a name the org already has, and the page says why.
    const keys = page.getByRole("list", { name: "Enrollment keys" }).getByRole("listitem");
    await expect(keys).toHaveCount(1);
    const taken = (await keys.first().getAttribute("aria-label")) ?? "";
    await form.getByLabel("Tags", { exact: true }).fill("");
    await form.getByLabel("Key name").fill(taken);
    await form.getByRole("button", { name: "Make key" }).click();
    await expect(form.getByRole("alert")).toHaveText(
      "The organization already has an enrollment key with that name.",
    );

    // Without a name, two keys in a row still get different ones.
    await form.getByLabel("Key name").fill("");
    await form.getByRole("button", { name: "Make key" }).click();
    await expect(page.getByRole("group", { name: "Enroll command" })).toBeVisible();
    await expect(keys).toHaveCount(2);
    await expect(keys.first()).toContainText(/^prod \d{4}-\d\d-\d\d \d\d:\d\d:\d\d/u);
    await expectAccessible(page);
    await page.setViewportSize(VIEWPORTS.phone);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
    await page.setViewportSize(VIEWPORTS.desktop);

    // Revoking with its machines takes the running agent down too.
    const row = page.getByRole("listitem", { name: taken });
    await expect(row).toContainText("1 online of 1 enrolled");
    await row.getByRole("link", { name: `Machines enrolled with ${taken}` }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines?owner=${org}&key=${key.id}`);
    await expect(page.getByRole("button", { name: `Remove filter key=${key.id}` })).toBeVisible();
    await page.goBack();
    await page.getByRole("button", { name: `Revoke ${taken}` }).click();
    const ask = page.getByRole("dialog", { name: `Revoke ${taken}?` });
    await ask.getByLabel("Also revoke the machine it enrolled").check();
    await ask.getByRole("button", { name: "Revoke key" }).click();
    await expect(page.getByText("Revoked 1 machine too.")).toBeVisible();
    await oneMachine(page, auth, org, agent, "revoked");
    await expect
      .poll(() => agent.state(), { timeout: 10_000, message: agent.log() })
      .toBe("revoked");
  } finally {
    await agent.stop();
  }
});

test("a member cannot make keys or add machines", async ({ page, auth, browser }) => {
  const org = await ownedOrg(page, auth);
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    await other.page.goto(`${auth.origin}/app/machines/keys?owner=${org}`);
    await expect(other.page.getByText("Only owners can make or revoke keys.")).toBeVisible();
    await expect(other.page.getByRole("form", { name: "New enrollment key" })).toBeHidden();
    await other.page.goto(`${auth.origin}/app/machines/add?owner=${org}`);
    await expect(other.page.getByText(/^Only owners of .+ can add machines/u)).toBeVisible();
    const denied = await other.page.request.post(`${auth.origin}/api/fleet/keys`, {
      data: { org_id: org, name: unique("key "), tags: { environment: "prod" } },
    });
    expect(denied.status()).toBe(403);
  } finally {
    await other.close();
  }
});

test("add a machine to your own account, the default owner", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/machines/add`);
  await expect(page.getByLabel("Owner")).toHaveValue("0");
  await page.getByRole("button", { name: "Make key and show the command" }).click();
  await enrollFromPage(page);
  await expect(page.getByRole("region", { name: "Connection" }).getByRole("status")).toHaveText(
    "Waiting for the first heartbeat…",
  );
  await page.setViewportSize(VIEWPORTS.phone);
  await expectNoHorizontalOverflow(page);
  await expectAccessible(page);
});
