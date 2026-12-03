import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { fleetOfOne } from "./agents";
import { fixture } from "./drawings";
import { orgByApi, projectByApi } from "./orgs";
import {
  capture,
  createProject,
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  uploadCapture,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const section = (page: Page, name: string) => page.getByRole("region", { name });

test("a new account's Home says what is empty and every link goes where it says", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  for (const viewport of [VIEWPORTS.desktop, VIEWPORTS.phone]) {
    await page.setViewportSize(viewport);
    await page.goto(`${auth.origin}/app`);
    await expect(page.getByRole("heading", { name: "Home", level: 1 })).toBeVisible();
    await expect(section(page, "Debugging")).toContainText("No debug session running.");
    await expect(section(page, "Fleet")).toContainText("0 machines online");
    await expect(section(page, "Recent sessions")).toContainText("No investigation sessions yet");
    await expect(section(page, "Recent captures")).toContainText("No uploaded captures");
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
  }

  await page.setViewportSize(VIEWPORTS.desktop);
  const follow = async (where: string, link: string | RegExp, lands: RegExp) => {
    await page.goto(`${auth.origin}/app`);
    await section(page, where).getByRole("link", { name: link }).click();
    await expect(page).toHaveURL(lands);
  };
  await follow("Debugging", "Start one", /\/app\/debug\/start$/u);
  await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();
  await follow("Fleet", /machines online/u, /\/app\/machines$/u);
  await expect(page.getByRole("heading", { name: "Machines", level: 1 })).toBeVisible();
  await follow("Fleet", "Explore the live fleet", /\/app\/profiler\/live$/u);
  await expect(page.getByRole("group", { name: "Fleet scope" })).toBeVisible();
  await follow("Dashboards", "Fleet overview", /\/app\/profiler\/dashboards\/fleet-overview\?/u);
  await expect(page.locator("[data-saved=dashboard]")).toContainText("Fleet overview");
  await page.goto(`${auth.origin}/app`);
  await page.getByRole("link", { name: "Everything in the Profiler" }).click();
  await expect(page).toHaveURL(/\/app\/profiler$/u);

  await createProject(page, auth.origin);
  const uploaded = await uploadCapture(page, auth.origin, capture("shop-head.usprof"));
  await follow("Recent captures", "shop-head.usprof", /\/app\/profiler\/captures\/\d+$/u);
  expect(page.url()).toBe(`${auth.origin}/app/profiler/captures/${uploaded}`);
});

test("Home links to the running debug session, the fleet, and recent sessions", async ({
  page,
  auth,
}) => {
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
    const project = await projectByApi(page, auth, org, unique("p-"));
    const started = await page.request.post(`${auth.origin}/api/debug/sessions`, {
      data: { machine: machine.id, project, pid: program.pid },
    });
    expect(started.status(), await started.text()).toBe(201);
    const debug = ((await started.json()) as { id: number }).id;
    // Test services detach a second after a session's last page goes, so one stays open.
    const tab = await page.context().newPage();
    await tab.goto(`${auth.origin}/app/debug/s/${debug}`);
    await expect(tab.getByRole("region", { name: "Remote session" })).toBeVisible();

    // A session in the org, started the way a person does.
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${auth.origin}/app/profiler/live?org=${org}`);
    await page.getByRole("button", { name: "File", exact: true }).click();
    await page.getByRole("menuitem", { name: "Start an investigation session" }).click();
    await expect(page).toHaveURL(/\/app\/profiler\/sessions\/\d+\?/u);
    const session = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";

    await page.goto(`${auth.origin}/app?owner=${org}`);
    await expect(section(page, "Fleet")).toContainText("1 machine online");
    await expectAccessible(page);
    await section(page, "Fleet").getByRole("link", { name: "1 machine online" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines?owner=${org}`);
    await expect(page.getByRole("link", { name: machine.hostname })).toBeVisible();

    await page.goto(`${auth.origin}/app?owner=${org}`);
    await section(page, "Recent sessions")
      .getByRole("link", { name: `Session ${session}` })
      .click();
    await expect(page).toHaveURL(new RegExp(`/app/profiler/sessions/${session}\\?`, "u"));
    await expect(page.locator("[data-saved=session]")).toContainText(`Session ${session}`);

    await page.goto(`${auth.origin}/app`);
    const resume = section(page, "Debugging").getByRole("link", {
      name: `Resume ${machine.hostname} pid ${program.pid}`,
    });
    await page.setViewportSize(VIEWPORTS.phone);
    await expectNoHorizontalOverflow(page);
    await expectAccessible(page);
    await resume.click();
    await expect(page).toHaveURL(`${auth.origin}/app/debug/s/${debug}`);
    await expect(page.getByRole("region", { name: "Remote session" })).toContainText(
      String(program.pid),
    );
    const ended = await page.request.post(`${auth.origin}/api/debug/sessions/${debug}/end`);
    expect(ended.status()).toBe(204);
    await page.goto(`${auth.origin}/app`);
    await expect(section(page, "Debugging")).toContainText("No debug session running.");
  } finally {
    program.kill("SIGKILL");
    await agent.stop();
  }
});

test("Home and the hub open on the owner last shown, and never show one owner's lists as another's", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  const name = unique("Owner ");
  const org = await orgByApi(page, auth, name);
  await page.setViewportSize(VIEWPORTS.desktop);
  await page.goto(`${auth.origin}/app`);
  await expect(section(page, "Fleet")).toContainText("in Personal.");
  await page.getByLabel("Owner").selectOption({ label: name });
  await expect(page).toHaveURL(`${auth.origin}/app?owner=${org}`);
  await expect(section(page, "Fleet")).toContainText(`in ${name}.`);

  // A bare link opens the owner last shown, on Home and the hub alike.
  await page.goto(`${auth.origin}/app`);
  await expect(page).toHaveURL(`${auth.origin}/app?owner=${org}`);
  await expect(section(page, "Fleet")).toContainText(`in ${name}.`);
  await page.goto(`${auth.origin}/app/profiler`);
  await expect(page).toHaveURL(`${auth.origin}/app/profiler?owner=${org}`);
  await expect(page.getByLabel("Owner")).toHaveValue(String(org));
  await page.getByLabel("Owner").selectOption("0");
  await expect(page).toHaveURL(`${auth.origin}/app/profiler`);
  await page.goto(`${auth.origin}/app`);
  await expect(section(page, "Fleet")).toContainText("in Personal.");
  await expect(page).toHaveURL(`${auth.origin}/app`);

  // An org you are not in fails on its own; Back to it must not keep the last owner's lists.
  for (const where of ["/app", "/app/profiler"]) {
    await page.goto(`${auth.origin}${where}?owner=999999999`);
    const failed = page.getByText("Could not load the dashboards");
    await expect(failed).toBeVisible();
    await page.getByLabel("Owner").selectOption({ label: name });
    const dashboards = page.getByRole("list", { name: "Dashboards" });
    await expect(dashboards).toBeVisible();
    await page.goBack();
    await expect(failed).toBeVisible();
    await expect(dashboards).toBeHidden();
  }
});
