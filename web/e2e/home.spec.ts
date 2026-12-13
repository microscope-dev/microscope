import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne } from "./agents";
import { expectAccessible, expectNoHorizontalOverflow, skipServices, VIEWPORTS } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const panel = (page: Page, name: string) => page.getByRole("region", { name, exact: true });

/** The shell recording a page as a visit, once someone has stayed on it a moment. */
const visitRecorded = (page: Page) =>
  page.waitForResponse(
    (response) =>
      response.url().endsWith("/api/users/me/visits") && response.request().method() === "POST",
  );

test("a new account's Home says what is empty and every link goes where it says", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  for (const viewport of [VIEWPORTS.desktop, VIEWPORTS.phone]) {
    await page.setViewportSize(viewport);
    await page.goto(`${auth.origin}/app`);
    await expect(page.getByRole("heading", { name: "Home", level: 1 })).toBeVisible();
    await expect(panel(page, "Fleet")).toContainText("No machines are reporting yet");
    await expect(panel(page, "Investigation sessions")).toContainText("No saved sessions yet");
    await expect(panel(page, "Recently visited")).toContainText("show up here");
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
  }

  await page.setViewportSize(VIEWPORTS.desktop);
  const follow = async (where: string, link: string, lands: RegExp) => {
    await page.goto(`${auth.origin}/app`);
    await panel(page, where).getByRole("link", { name: link, exact: true }).click();
    await expect(page).toHaveURL(lands);
  };
  await follow("Fleet", "Add a machine", /\/app\/machines\/add$/u);
  await follow("Fleet", "All machines", /\/app\/machines$/u);
  await expect(page.getByRole("heading", { name: "Machines", level: 1 })).toBeVisible();
  await follow("Investigation sessions", "Explore the live fleet", /\/app\/dashboards\/live$/u);
  await expect(page.getByRole("heading", { name: "CPU profile" })).toBeVisible();
  await follow("Investigation sessions", "Open Dashboards", /\/app\/dashboards$/u);
});

test("Home leads into the live fleet, saved sessions, machines, and recent pages", async ({
  page,
  auth,
}) => {
  // This journey waits for three separate visit timers and audits both viewports.
  test.setTimeout(30_000);
  const { agent, machine, org } = await fleetOfOne(page, auth);
  try {
    const orgName = (
      (await (await page.request.get(`${auth.origin}/api/orgs/${org}`)).json()) as {
        name: string;
      }
    ).name;

    // The live fleet, then a session started from it the way a person does. Staying on
    // each records it as a visit.
    let recorded = visitRecorded(page);
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${auth.origin}/app`);
    const fleet = panel(page, "Fleet");
    await expect(fleet.getByRole("region", { name: `${orgName} fleet` })).toContainText(
      "1 of 1 machine live",
    );
    await fleet.getByRole("link", { name: `Live dashboard for prod in ${orgName}` }).click();
    await expect(page).toHaveURL(
      new RegExp(`/app/dashboards/live\\?(?=.*org=${org})(?=.*environment=prod)`, "u"),
    );
    await expect(page.getByLabel("Environment")).toHaveValue("prod");
    expect((await recorded).status()).toBe(204);
    recorded = visitRecorded(page);
    await page.getByRole("button", { name: "Save session…" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "Save session" }).click();
    await expect(page).toHaveURL(/\/app\/dashboards\/sessions\/\d+$/u);
    const session = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";
    expect((await recorded).status()).toBe(204);

    await page.goto(`${auth.origin}/app`);
    const recent = page.getByRole("list", { name: "Recently visited" });
    await expect(recent.getByRole("listitem")).toHaveCount(2);
    await expect(recent.getByRole("listitem").first()).toContainText(`Session ${session}`);
    await expect(recent.getByRole("listitem").nth(1)).toContainText(`environment = prod`);
    await expect(recent.getByRole("listitem").nth(1)).toContainText(`Live fleet · ${orgName}`);

    const sessions = page.getByRole("list", { name: "Investigation sessions" });
    await expect(sessions).toContainText(`Session ${session}`);
    await expectAccessible(page);

    await page.setViewportSize(VIEWPORTS.phone);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);

    await page.setViewportSize(VIEWPORTS.desktop);
    recorded = visitRecorded(page);
    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    expect((await recorded).status()).toBe(204);

    // Recent pages open what they name.
    await page.goto(`${auth.origin}/app`);
    await expect(recent.getByRole("listitem").first()).toContainText(machine.hostname);
    await recent.getByRole("link", { name: `Session ${session}` }).click();
    await expect(page).toHaveURL(new RegExp(`/app/dashboards/sessions/${session}$`, "u"));
    await expect(page.locator("[data-saved=session]")).toContainText(`Session ${session}`);
  } finally {
    await agent.stop();
  }
});
