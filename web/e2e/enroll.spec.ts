import { hostname } from "node:os";

import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne, oneMachine, runAgent } from "./agents";
import { orgByApi } from "./orgs";
import { skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const COMMAND = /^MICROSCOPE_ENROLL='(http:\/\/mse_[a-z0-9]+@[^']+)' microscope agent run$/u;

const commandOf = (page: Page) =>
  page.getByRole("group", { name: "Enroll command" }).locator("code").first();

async function enrollFromPage(page: Page): Promise<string> {
  const command = (await commandOf(page).textContent()) ?? "";
  const enroll = COMMAND.exec(command.trim())?.[1];
  expect(enroll, command).toBeDefined();
  return enroll ?? "";
}

test("add a machine: make a key, run the command, see it connect, revoke the key", async ({
  page,
  auth,
}) => {
  test.setTimeout(30_000);
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Fleet "));
  await page.goto(`${auth.origin}/app/machines/add?owner=${org}`);
  const form = page.getByRole("form", { name: "New enrollment key" });
  await form.getByLabel("Environment").fill("staging");
  await form.getByLabel("Tags", { exact: true }).fill("team=payments");
  const keyName = unique("key ");
  await form.getByLabel("Key name").fill(keyName);
  await form.getByRole("button", { name: "Make key and show the command" }).click();

  const status = page.getByRole("region", { name: "Connection" }).getByRole("status");
  await expect(status).toHaveText("Waiting for the first heartbeat…");
  const enroll = await enrollFromPage(page);

  const agent = await runAgent(enroll);
  try {
    await expect(status).toHaveText(`Connected. ${hostname()} is online.`, { timeout: 10_000 });
    const enrolled = page.getByRole("list", { name: "Enrolled machines" });
    await expect(enrolled.getByRole("link", { name: hostname() })).toHaveAttribute(
      "href",
      /^\/app\/machines\/\d+$/u,
    );

    // Revoke the key; the already-enrolled machine keeps running.
    await page.getByRole("link", { name: "Enrollment keys" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines/keys?owner=${org}`);
    await expect(page.getByLabel("Owner")).toHaveValue(String(org));
    await expect(
      page.getByRole("navigation", { name: "Breadcrumb" }).getByRole("link", { name: "Machines" }),
    ).toHaveAttribute("href", `/app/machines?owner=${org}`);
    const row = page.getByRole("listitem", { name: keyName });
    await expect(row).toContainText("staging, team=payments");
    await expect(row).toContainText("1 use, 1 online of 1 enrolled");
    await row.getByRole("button", { name: `Revoke ${keyName}` }).click();
    const ask = page.getByRole("dialog", { name: `Revoke ${keyName}?` });
    await ask.getByRole("button", { name: "Revoke key" }).click();
    await expect(ask).toBeHidden();
    await expect(row).toContainText("revoked");
    expect(await agent.state()).toBe("enrolled");
  } finally {
    await agent.stop();
  }
});

test("enrollment keys: bad tags show error, revoke with its machines takes agent down", async ({
  page,
  auth,
}) => {
  const { org, agent } = await fleetOfOne(page, auth);
  try {
    await page.goto(`${auth.origin}/app/machines/keys?owner=${org}`);
    const form = page.getByRole("form", { name: "New enrollment key" });
    await form.getByLabel("Tags", { exact: true }).fill("team");
    await form.getByRole("button", { name: "Make key" }).click();
    await expect(form.getByRole("alert")).toHaveText(
      'Write tags as key=value pairs split by commas, not "team".',
    );

    const keys = page.getByRole("list", { name: "Enrollment keys" }).getByRole("listitem");
    const taken = (await keys.first().getAttribute("aria-label")) ?? "";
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
