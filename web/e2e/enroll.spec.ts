import { hostname } from "node:os";

import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { fleetOfOne, keyByApi, oneMachine, overviewLoaded, runAgent } from "./agents";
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

const commandOf = (page: Page) =>
  page.getByRole("group", { name: "Enroll command" }).locator("code").first();

/** The MICROSCOPE_ENROLL value out of the command the page shows. */
async function enrollFromPage(page: Page): Promise<string> {
  const command = (await commandOf(page).textContent()) ?? "";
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

    // A second key waits for its own first machine, not the one that just connected.
    await form.getByLabel("Key name").fill(unique("key "));
    await form.getByRole("button", { name: "Make key and show the command" }).click();
    await expect.poll(() => enrollFromPage(page)).not.toBe(enroll);
    // Read once, not retried: the old key's state must not show even for a moment.
    expect(await status.textContent()).toBe("Waiting for the first heartbeat…");
    await expect(enrolled).toBeHidden();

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
    await form.getByRole("button", { name: "Make key" }).click();
    await expect(keys).toHaveCount(3);
    await expect(form.getByRole("alert")).toBeHidden();
    const unnamed = /^prod \d{4}-\d\d-\d\d \d\d:\d\d:\d\d [0-9a-f]{4}$/u;
    await expect(keys.nth(0)).toHaveAttribute("aria-label", unnamed);
    await expect(keys.nth(1)).toHaveAttribute("aria-label", unnamed);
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

test("a member cannot make, revoke, or add machines with keys", async ({ page, auth, browser }) => {
  const org = await ownedOrg(page, auth);
  const key = await keyByApi(page, auth, org);
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    const role = overviewLoaded(other.page);
    await other.page.goto(`${auth.origin}/app/machines/keys?owner=${org}`);
    await role;
    await expect(other.page.getByText("Only owners can make or revoke keys.")).toBeVisible();
    await expect(other.page.getByRole("form", { name: "New enrollment key" })).toBeHidden();
    const row = other.page.locator(`#key-${key.id}`);
    await expect(row).toBeVisible();
    await expect(row.getByRole("button", { name: /^Revoke /u })).toBeHidden();
    const refused = await other.page.request.post(
      `${auth.origin}/api/fleet/keys/${key.id}/revoke`,
      { data: { machines: true } },
    );
    expect(refused.status()).toBe(403);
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

test("a new key's command leaves with its owner, and once the key is revoked", async ({
  page,
  auth,
}) => {
  const org = await ownedOrg(page, auth);
  const command = page.getByRole("group", { name: "Enroll command" });
  for (const [path, submit] of [
    ["keys", "Make key"],
    ["add", "Make key and show the command"],
  ] as const) {
    await page.goto(`${auth.origin}/app/machines/${path}`);
    await page.getByLabel("Owner").selectOption(String(org));
    await expect(page).toHaveURL(`${auth.origin}/app/machines/${path}?owner=${org}`);
    await page.getByRole("button", { name: submit }).click();
    await expect(command).toBeVisible();
    // Back and Forward switch owners without the picker, and the secret still goes.
    await page.goBack();
    await expect(page).toHaveURL(`${auth.origin}/app/machines/${path}`);
    await expect(command).toBeHidden();
    await page.goForward();
    await expect(page.getByRole("button", { name: submit })).toBeVisible();
    await expect(command).toBeHidden();
  }

  await page.goto(`${auth.origin}/app/machines/keys?owner=${org}`);
  const name = unique("key ");
  await page.getByLabel("Key name").fill(name);
  await page.getByRole("button", { name: "Make key" }).click();
  await expect(command).toContainText("mse_");
  await page.getByRole("button", { name: `Revoke ${name}` }).click();
  await page
    .getByRole("dialog", { name: `Revoke ${name}?` })
    .getByRole("button", {
      name: "Revoke key",
    })
    .click();
  await expect(page.getByRole("listitem", { name })).toContainText("revoked");
  await expect(command).toBeHidden();
});

test("keys and add pages: back to an org you are not in after your own", async ({ page, auth }) => {
  await signedIn(page, auth);
  for (const [path, own] of [
    ["keys", page.getByRole("region", { name: "New key" })],
    ["add", page.getByRole("form", { name: "New enrollment key" })],
  ] as const) {
    await page.goto(`${auth.origin}/app/machines/${path}?owner=999999999`);
    const gone = page.getByText("You are not in this organization");
    await expect(gone).toBeVisible();
    // The picker names the org rather than claiming Personal, so Personal is a change.
    await expect(page.getByLabel("Owner")).toHaveValue("999999999");
    await page.getByLabel("Owner").selectOption("0");
    await expect(page).toHaveURL(`${auth.origin}/app/machines/${path}`);
    await expect(own).toBeVisible();
    await expect(gone).toBeHidden();
    // Your own page loaded last; it must not stand in for the org you are not in.
    await page.goBack();
    await expect(gone).toBeVisible();
    await expect(own).toBeHidden();
  }
});
