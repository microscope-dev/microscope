import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne } from "./agents";
import { fixture } from "./drawings";
import { projectByApi } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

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
    await expect(panel(page, "Profiling sessions")).toContainText("No saved sessions yet");
    await expect(panel(page, "Debug sessions")).toContainText("You have not debugged anything");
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
  await follow("Profiling sessions", "Explore the live fleet", /\/app\/profiler\/live$/u);
  await expect(page.getByRole("group", { name: "Fleet scope" })).toBeVisible();
  await follow("Profiling sessions", "Open the Profiler", /\/app\/profiler$/u);
  await follow("Debug sessions", "Start debugging", /\/app\/debug\/start$/u);
  await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();
});

test("Home leads into the live fleet, a running debug session, saved sessions, and recent pages", async ({
  page,
  auth,
}) => {
  // This journey waits for three separate visit timers and audits both viewports.
  test.setTimeout(30_000);
  const program = spawn(fixture("attach"), [], { stdio: ["pipe", "pipe", "ignore"] });
  await new Promise<void>((ready, failed) => {
    createInterface({ input: program.stdout }).on("line", (line) => {
      if (line === "READY") {
        ready();
      }
    });
    program.on("error", failed);
  });
  const { agent, machine, org } = await fleetOfOne(page, auth, { MICROSCOPE_DEBUG_ALLOW: "true" });
  try {
    const orgName = (
      (await (await page.request.get(`${auth.origin}/api/orgs/${org}`)).json()) as {
        name: string;
      }
    ).name;
    const project = await projectByApi(page, auth, org, unique("p-"));
    const started = await page.request.post(`${auth.origin}/api/debug/sessions`, {
      data: { machine: machine.id, project, pid: program.pid },
    });
    expect(started.status(), await started.text()).toBe(201);
    const debug = ((await started.json()) as { id: number }).id;
    // Test services detach seconds after a session's last page goes, so one stays open.
    const tab = await page.context().newPage();
    await tab.goto(`${auth.origin}/app/debug/s/${debug}`);
    await expect(tab.getByRole("region", { name: "Remote session" })).toBeVisible();

    // The live fleet, then a session started from it the way a person does. Staying on
    // each records it as a visit.
    let recorded = visitRecorded(page);
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${auth.origin}/app`);
    const fleet = panel(page, "Fleet");
    await expect(fleet.getByRole("region", { name: `${orgName} fleet` })).toContainText(
      "1 of 1 machine live",
    );
    await fleet.getByRole("link", { name: `Live profile of prod in ${orgName}` }).click();
    await expect(page).toHaveURL(
      new RegExp(
        `/app/profiler/live\\?(?=.*org=${org})(?=.*filter=deployment\\.environment%3Aprod)`,
        "u",
      ),
    );
    await expect(page.getByRole("group", { name: "Fleet scope" })).toContainText(
      "deployment.environment",
    );
    expect((await recorded).status()).toBe(204);
    recorded = visitRecorded(page);
    await page.getByRole("button", { name: "File", exact: true }).click();
    await page.getByRole("menuitem", { name: "Start an investigation session" }).click();
    await expect(page).toHaveURL(/\/app\/profiler\/sessions\/\d+\?/u);
    const session = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";
    expect((await recorded).status()).toBe(204);

    await page.goto(`${auth.origin}/app`);
    const recent = page.getByRole("list", { name: "Recently visited" });
    await expect(recent.getByRole("listitem")).toHaveCount(2);
    await expect(recent.getByRole("listitem").first()).toContainText(`Session ${session}`);
    await expect(recent.getByRole("listitem").nth(1)).toContainText(
      `deployment.environment = prod`,
    );
    await expect(recent.getByRole("listitem").nth(1)).toContainText(`Live fleet · ${orgName}`);

    const sessions = page.getByRole("list", { name: "Profiling sessions" });
    await expect(sessions).toContainText(`Session ${session}`);
    await expectAccessible(page);

    // The running debug session resumes from Home, on a phone too.
    const debugging = panel(page, "Debug sessions");
    const resume = debugging.getByRole("link", {
      name: `Resume ${machine.hostname} pid ${program.pid}`,
    });
    await expect(resume).toBeVisible();
    await page.setViewportSize(VIEWPORTS.phone);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
    await resume.click();
    await expect(page).toHaveURL(`${auth.origin}/app/debug/s/${debug}`);
    await expect(page.getByRole("region", { name: "Remote session" })).toContainText(
      String(program.pid),
    );

    // Once it ends, Home still lists it and leads to the machine to debug again.
    const ended = await page.request.post(`${auth.origin}/api/debug/sessions/${debug}/end`);
    expect(ended.status()).toBe(204);
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${auth.origin}/app`);
    await expect(debugging).toContainText(`pid ${program.pid}`);
    await expect(debugging).toContainText("ended");
    await expect(debugging.getByText("Live", { exact: true })).toBeHidden();
    recorded = visitRecorded(page);
    await debugging.getByRole("link", { name: machine.hostname, exact: true }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines/${machine.id}`);

    // Recent pages open what they name.
    expect((await recorded).status()).toBe(204);
    await page.goto(`${auth.origin}/app`);
    await expect(recent.getByRole("listitem").first()).toContainText(machine.hostname);
    await recent.getByRole("link", { name: `Session ${session}` }).click();
    await expect(page).toHaveURL(new RegExp(`/app/profiler/sessions/${session}\\?`, "u"));
    await expect(page.locator("[data-saved=session]")).toContainText(`Session ${session}`);
  } finally {
    program.kill("SIGKILL");
    await agent.stop();
  }
});
