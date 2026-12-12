import { readFile } from "node:fs/promises";
import { arch, release } from "node:os";

import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne, overviewLoaded } from "./agents";
import { join, someoneElse } from "./orgs";
import { expectAccessible, expectNoHorizontalOverflow, skipServices, VIEWPORTS } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const CAPABILITY_LABEL: Record<string, string> = {
  bpf: "BPF",
  perfmon: "PERFMON",
  sys_ptrace: "SYS_PTRACE",
  sys_admin: "SYS_ADMIN",
};

/** A fact from a page section's description list, such as Kernel under Host. */
const fact = (page: Page, section: string, label: string) =>
  page
    .getByRole("region", { name: section })
    .locator("dt", { hasText: new RegExp(`^${label}$`, "u") })
    .locator("+ dd");

async function osName(): Promise<string> {
  const text = await readFile("/etc/os-release", "utf8");
  return /^PRETTY_NAME="?([^"\n]*)"?$/mu.exec(text)?.[1] ?? "";
}

test("a machine: its host, network, and capabilities, a crash event, and a link to its profiles", async ({
  page,
  auth,
}) => {
  await page.setViewportSize(VIEWPORTS.desktop);
  const { org, key, node, agent, machine } = await fleetOfOne(page, auth);
  try {
    const detail = (await (
      await page.request.get(`${auth.origin}/api/fleet/machines/${machine.id}`)
    ).json()) as { inventory: { network?: { interfaces: { name: string }[] } } };

    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(machine.hostname);
    await expect(page.getByText("Online", { exact: true })).toBeVisible();
    await expect(fact(page, "Host", "Kernel")).toHaveText(release());
    await expect(fact(page, "Host", "Architecture")).toHaveText(
      arch() === "x64" ? "x86_64" : arch(),
    );
    await expect(fact(page, "Host", "OS")).toHaveText(await osName());
    await expect(fact(page, "Kubernetes", "Node")).toHaveText(node);
    await expect(page.getByRole("region", { name: "Cloud" })).toContainText(
      "Not on a cloud the agent recognizes.",
    );
    await expect(fact(page, "Tags", "Environment")).toHaveText("prod");
    await expect(fact(page, "Tags", "cluster")).toHaveText("lab-1");
    await expect(fact(page, "Tags", "team")).toHaveText("search");

    // Every interface the agent reported, by name.
    const names = (detail.inventory.network?.interfaces ?? []).map((each) => each.name);
    expect(names.length).toBeGreaterThan(0);
    const interfaces = page.getByRole("list", { name: "Network interfaces" }).getByRole("listitem");
    await expect(interfaces).toHaveCount(names.length);
    for (const name of names) {
      await expect(interfaces.filter({ hasText: name }).first()).toBeVisible();
    }

    // One badge per capability, saying yes or no to match what the agent reported.
    const badges = page.getByRole("list", { name: "Capabilities" }).getByRole("listitem");
    await expect(badges).toHaveCount(4);
    for (const [capability, label] of Object.entries(CAPABILITY_LABEL)) {
      const has = (machine.capabilities ?? []).includes(capability);
      await expect(badges.filter({ hasText: label })).toContainText(has ? ": yes" : ": no");
    }

    await expect(page.getByText("Nothing unusual has happened to this agent.")).toBeVisible();
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);

    // A crash shows up as an event once the agent comes back.
    await agent.crashAndRestart();
    await expect
      .poll(
        async () => {
          const answer = await page.request.get(`${auth.origin}/api/fleet/machines/${machine.id}`);
          return ((await answer.json()) as { events: { kind: string }[] }).events.map(
            (each) => each.kind,
          );
        },
        { timeout: 10_000 },
      )
      .toContain("agent_died");
    await page.reload();
    await expect(page.getByRole("list", { name: "Agent events" })).toContainText(
      "The agent stopped without saying goodbye",
    );

    await page.setViewportSize(VIEWPORTS.phone);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
    await page.setViewportSize(VIEWPORTS.desktop);

    // The key link opens the keys of the machine's org, not your own.
    const keyLink = fact(page, "Enrollment", "Key").getByRole("link");
    await expect(keyLink).toHaveAttribute("href", `/app/machines/keys?owner=${org}#key-${key.id}`);
    await keyLink.click();
    await expect(page.locator(`#key-${key.id}`)).toBeVisible();
    await page.goBack();

    await page.getByRole("link", { name: "Open in Dashboards" }).click();
    await expect(page).toHaveURL(/\/app\/dashboards\/live\?/u);
    const params = new URL(page.url()).searchParams;
    expect(params.get("machine")).toBe(String(machine.id));
    expect(params.get("org")).toBe(String(org));
    await expect(page.getByRole("heading", { name: "CPU profile" })).toBeAttached();
  } finally {
    await agent.stop();
  }
});

test("revoking a machine: confirmed, kept after a reload, and the agent is refused", async ({
  page,
  auth,
}) => {
  const { org, agent, machine } = await fleetOfOne(page, auth);
  try {
    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    const ask = page.getByRole("dialog", { name: `Revoke ${machine.hostname}?` });

    // Cancel changes nothing.
    await page.getByRole("button", { name: "Revoke", exact: true }).click();
    await expect(ask).toBeVisible();
    await expectAccessible(page);
    await ask.getByRole("button", { name: "Cancel" }).click();
    await expect(ask).toBeHidden();
    await expect(page.getByText("Online", { exact: true })).toBeVisible();
    expect(await agent.state()).toBe("enrolled");

    await page.getByRole("button", { name: "Revoke", exact: true }).click();
    await ask.getByRole("button", { name: "Revoke machine" }).click();
    await expect(ask).toBeHidden();
    await expect(page.getByText("Revoked", { exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Revoke", exact: true })).toBeHidden();

    await page.reload();
    await expect(page.getByText("Revoked", { exact: true })).toBeVisible();
    await expect(page.getByText(/^Revoked (just now|\d+ seconds ago)$/u)).toBeVisible();

    // The agent's next poll is refused, so it forgets its key and stops.
    await expect
      .poll(() => agent.state(), { timeout: 10_000, message: agent.log() })
      .toBe("revoked");

    await page.goto(`${auth.origin}/app/machines?owner=${org}&state=revoked`);
    await expect(
      page.getByRole("grid", { name: "Machines" }).getByRole("row").filter({ hasText: "Revoked" }),
    ).toHaveCount(1);
    await expect(
      page.getByRole("list", { name: "Status" }).getByRole("button", { name: "1 Revoked" }),
    ).toBeVisible();
  } finally {
    await agent.stop();
  }
});

test("a member sees a machine but cannot revoke it, and loses it on leaving", async ({
  page,
  auth,
  browser,
}) => {
  const { org, agent, machine } = await fleetOfOne(page, auth);
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    await other.page.clock.install();
    const role = overviewLoaded(other.page);
    await other.page.goto(`${auth.origin}/app/machines/${machine.id}`);
    await expect(other.page.getByRole("heading", { level: 1 })).toHaveText(machine.hostname);
    await expect(other.page.getByRole("link", { name: "Open in Dashboards" })).toBeVisible();
    // Revoke shows only once the role is known, so wait for it before checking it is absent.
    await role;
    await expect(other.page.getByRole("button", { name: "Revoke", exact: true })).toBeHidden();
    const denied = await other.page.request.post(
      `${auth.origin}/api/fleet/machines/${machine.id}/revoke`,
    );
    expect(denied.status()).toBe(403);
    expect(await agent.state()).toBe("enrolled");

    // Removed from the org, the next refresh says the machine is gone instead of showing it.
    const members = (await (
      await page.request.get(`${auth.origin}/api/orgs/${org}/members`)
    ).json()) as { id: number; username: string }[];
    const id = members.find((each) => each.username === other.who.username)?.id;
    const removed = await page.request.delete(`${auth.origin}/api/orgs/${org}/members/${id}`);
    expect(removed.status(), await removed.text()).toBe(204);
    await other.page.clock.fastForward(10_000);
    await expect(other.page.getByText("No such machine")).toBeVisible();
    await expect(other.page.getByRole("region", { name: "Host" })).toBeHidden();
  } finally {
    await other.close();
    await agent.stop();
  }
});

test("a machine that is not yours, or not a machine at all", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/machines/999999999`);
  await expect(page.getByText("No such machine")).toBeVisible();
  await expect(page.getByRole("alert")).toBeHidden();
  await page.goto(`${auth.origin}/app/machines/not-a-number`);
  await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
});
