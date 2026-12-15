import { arch, release } from "node:os";

import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne } from "./agents";
import { skipServices } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const fact = (page: Page, section: string, label: string) =>
  page
    .getByRole("region", { name: section })
    .locator("dt", { hasText: new RegExp(`^${label}$`, "u") })
    .locator("+ dd");

test("a machine shows its host, tags, opens in Dashboards, and can be revoked", async ({
  page,
  auth,
}) => {
  const { org, key, node, agent, machine } = await fleetOfOne(page, auth);
  try {
    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(machine.hostname);
    await expect(page.getByText("Online", { exact: true })).toBeVisible();
    await expect(fact(page, "Host", "Kernel")).toHaveText(release());
    await expect(fact(page, "Host", "Architecture")).toHaveText(
      arch() === "x64" ? "x86_64" : arch(),
    );
    await expect(fact(page, "Kubernetes", "Node")).toHaveText(node);
    await expect(fact(page, "Tags", "Environment")).toHaveText("prod");
    await expect(fact(page, "Tags", "cluster")).toHaveText("lab-1");
    await expect(
      page.getByRole("list", { name: "Capabilities" }).getByRole("listitem"),
    ).toHaveCount(4);

    const keyLink = fact(page, "Enrollment", "Key").getByRole("link");
    await expect(keyLink).toHaveAttribute("href", `/app/machines/keys?owner=${org}#key-${key.id}`);

    await page.getByRole("link", { name: "Open in Dashboards" }).click();
    await expect(page).toHaveURL(/\/app\/dashboards\/live\?/u);
    const params = new URL(page.url()).searchParams;
    expect(params.get("machine")).toBe(String(machine.id));
    expect(params.get("org")).toBe(String(org));
    await page.goBack();

    await page.getByRole("button", { name: "Revoke", exact: true }).click();
    const ask = page.getByRole("dialog", { name: `Revoke ${machine.hostname}?` });
    await ask.getByRole("button", { name: "Revoke machine" }).click();
    await expect(ask).toBeHidden();
    await expect(page.getByText("Revoked", { exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Revoke", exact: true })).toBeHidden();

    await page.reload();
    await expect(page.getByText("Revoked", { exact: true })).toBeVisible();
    await expect
      .poll(() => agent.state(), { timeout: 10_000, message: agent.log() })
      .toBe("revoked");
  } finally {
    await agent.stop();
  }
});

test("a missing machine says so without an error banner", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/machines/999999999`);
  await expect(page.getByText("No such machine")).toBeVisible();
  await expect(page.getByRole("alert")).toBeHidden();
  await page.goto(`${auth.origin}/app/machines/not-a-number`);
  await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
});
