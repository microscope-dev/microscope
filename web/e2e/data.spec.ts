import { type ChildProcess, spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";

import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { join, orgByApi, projectByApi, roleByApi, someoneElse } from "./orgs";
import { microscopeBinary, skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const dataPage = (app: AuthApp, org: number, tab: string) =>
  `${app.origin}/app/orgs/${org}/data/${tab}`;

/** An org with one project in it, owned by the page's person. */
async function orgWithProject(page: Page, app: AuthApp) {
  await signedIn(page, app);
  const org = await orgByApi(page, app, unique("Org "));
  const projectName = unique("Project ");
  const project = await projectByApi(page, app, org, projectName);
  return { org, project, projectName };
}

/**
 * Enrolls a real `microscope agent` in the org. Enrolling marks it live, which is all a burst
 * needs; recording stays off so the test does not profile the machine.
 */
async function startAgent(page: Page, app: AuthApp, org: number) {
  const key = await page.request.post(`${app.origin}/api/fleet/keys`, {
    data: { org_id: org, name: unique("key "), tags: { environment: "prod" } },
  });
  expect(key.status(), await key.text()).toBe(201);
  const { enroll_url: enroll } = (await key.json()) as { enroll_url: string };
  const state = await mkdtemp(path.join(tmpdir(), "microscope-e7-agent-"));
  const log: string[] = [];
  const child: ChildProcess = spawn(microscopeBinary, ["agent", "run", "--config", "/dev/null"], {
    env: {
      ...process.env,
      MICROSCOPE_ENROLL: enroll,
      MICROSCOPE_STATE_DIR: state,
      MICROSCOPE_TEST_DIE_WITH_PARENT: String(process.pid),
      MICROSCOPE_CLOUD_METADATA: "false",
      MICROSCOPE_RECORD_ENABLED: "false",
    },
    stdio: ["ignore", "ignore", "pipe"],
  });
  child.stderr?.on("data", (chunk: Buffer) => log.push(chunk.toString()));
  try {
    await expect
      .poll(
        async () => {
          const answer = await page.request.get(`${app.origin}/api/data/recording?org=${org}`);
          return ((await answer.json()) as { machines: unknown[] }).machines.length;
        },
        { timeout: 10_000 },
      )
      .toBe(1);
  } catch (error) {
    // The log is only worth reading once the wait is over.
    throw new Error(`agent never went live: ${log.join("")}`, { cause: error });
  }
  return {
    stop: async () => {
      if (child.exitCode === null && child.signalCode === null) {
        await new Promise<void>((done) => {
          child.on("exit", () => done());
          child.kill("SIGKILL");
        });
      }
      await rm(state, { recursive: true, force: true });
    },
  };
}

test("services: add a routing rule, see it, delete it", async ({ page, auth }) => {
  const { org, projectName } = await orgWithProject(page, auth);
  await page.goto(dataPage(auth, org, "collection"));
  await expect(page.getByRole("tab", { name: "Collection", selected: true })).toBeVisible();
  await expect(page.getByText("No rules. Agents record what they are told to.")).toBeVisible();

  const pattern = unique("api-");
  await page.getByLabel("Pattern").fill(`${pattern}*`);
  await page.getByLabel("Into project").selectOption({ label: projectName });
  await page.getByLabel("As service").fill("api");
  await page.getByRole("button", { name: "Add rule" }).click();
  const rules = page.getByRole("list", { name: "Routing rules" }).getByRole("listitem");
  await expect(rules).toHaveCount(1);
  await expect(rules).toContainText(`Process name matches ${pattern}*`);
  await expect(rules).toContainText(`Record into ${projectName} as api`);

  await page.getByLabel("Pattern").fill("bash");
  await page.getByLabel("Action").selectOption("exclude");
  await expect(page.getByLabel("Into project")).toBeHidden();
  await page.getByRole("button", { name: "Add rule" }).click();
  await expect(rules).toHaveCount(2);
  await expect(rules.nth(1)).toContainText("Never record");

  // It is what services has, not just what the page drew.
  await page.reload();
  await expect(rules).toHaveCount(2);
  await page.getByRole("button", { name: `Delete rule ${pattern}*` }).click();
  await page
    .getByRole("dialog", { name: "Delete routing rule?" })
    .getByRole("button", { name: "Delete" })
    .click();
  await expect(rules).toHaveCount(1);
  await expect(rules).toContainText("bash");

  // A blank pattern is refused by services, which says why.
  await page.getByLabel("Pattern").fill("   ");
  await page.getByRole("button", { name: "Add rule" }).click();
  await expect(
    page.getByRole("alert").filter({ hasText: "Pattern must be 1 to 256 characters" }),
  ).toBeVisible();
});

test("services and privacy: a member reads but cannot change", async ({ page, auth, browser }) => {
  const { org } = await orgWithProject(page, auth);
  const made = await page.request.post(`${auth.origin}/api/data/rules`, {
    data: { orgId: org, kind: "process", pattern: "worker", action: "exclude" },
  });
  expect(made.status(), await made.text()).toBe(201);
  const rule = await page.request.post(`${auth.origin}/api/data/privacy/rules`, {
    data: {
      orgId: org,
      name: "mine",
      fields: ["process.name"],
      pattern: "cust_[0-9]+",
      action: "redact",
    },
  });
  expect(rule.status(), await rule.text()).toBe(201);
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    await other.page.goto(dataPage(auth, org, "collection"));
    await expect(
      other.page.getByRole("list", { name: "Routing rules" }).getByRole("listitem"),
    ).toContainText("worker");
    await expect(other.page.getByText("Only owners can change routing rules.")).toBeVisible();
    await expect(other.page.getByRole("button", { name: "Add rule" })).toBeHidden();
    await expect(other.page.getByRole("button", { name: "Delete rule worker" })).toBeHidden();
    await expect(other.page.getByRole("region", { name: "Unassigned services" })).toBeHidden();
    const denied = await other.page.request.post(`${auth.origin}/api/data/rules`, {
      data: { orgId: org, kind: "process", pattern: "x", action: "exclude" },
    });
    expect(denied.status()).toBe(403);

    await other.page.getByRole("tab", { name: "Privacy" }).click();
    await expect(other.page).toHaveURL(dataPage(auth, org, "privacy"));
    await expect(other.page.getByText("Only owners can add rules")).toBeVisible();
    await expect(other.page.getByRole("button", { name: "Add rule" })).toBeHidden();
    await expect(other.page.getByLabel("Rule name")).toBeHidden();
    await expect(other.page.getByRole("button", { name: "Delete" })).toBeHidden();
    // They may test the saved rules on sample text; Enter there must not try to save a rule.
    const saves: string[] = [];
    other.page.on("request", (request) => {
      if (request.method() === "POST" && request.url().endsWith("/api/data/privacy/rules")) {
        saves.push(request.url());
      }
    });
    await other.page.getByLabel("Sample text").fill("cust_1");
    await expect(other.page.getByText(/^Matched mine \(1\)\.$/u)).toBeVisible();
    await other.page.getByLabel("Sample text").press("Enter");
    // A later preview round trip means any save from Enter would have been sent by now.
    await other.page.getByLabel("Sample text").fill("cust_1 cust_2");
    await expect(other.page.getByText(/^Matched mine \(2\)\.$/u)).toBeVisible();
    await expect(other.page.getByRole("alert").filter({ hasText: /./u })).toHaveCount(0);
    expect(saves).toEqual([]);
  } finally {
    await other.close();
  }
});

test("recording: a new preset keeps the policy's machine cap", async ({ page, auth }) => {
  const { org, project, projectName } = await orgWithProject(page, auth);
  const capped = await page.request.put(`${auth.origin}/api/data/recording/policy`, {
    data: { orgId: org, projectId: project, environment: "prod", preset: "dev", machines: 2 },
  });
  expect(capped.status(), await capped.text()).toBe(204);
  await page.goto(dataPage(auth, org, "collection"));
  const saved = page.waitForResponse(
    (answer) => answer.request().method() === "PUT" && answer.url().endsWith("/recording/policy"),
  );
  await page.getByLabel(`Detail for ${projectName} in prod`).selectOption("max");
  expect((await saved).status()).toBe(204);
  const answer = await page.request.get(`${auth.origin}/api/data/recording?org=${org}`);
  const found = (await answer.json()) as {
    policies: { preset: string; machines: number | null }[];
  };
  expect(found.policies[0]).toMatchObject({ preset: "max", machines: 2 });
});

test("recording, storage, symbols: a reader sees no forms they cannot use", async ({
  page,
  auth,
  browser,
}) => {
  const { org, projectName } = await orgWithProject(page, auth);
  const other = await someoneElse(browser, auth);
  try {
    // New orgs give members read access.
    await join(page, other.page, auth, org, other.who.username);
    await other.page.goto(dataPage(auth, org, "collection"));
    await expect(other.page.getByLabel(`Detail for ${projectName} in prod`)).toHaveAttribute(
      "aria-disabled",
      "true",
    );
    await expect(
      other.page.getByText("Starting a burst needs write access to a project."),
    ).toBeVisible();
    await expect(other.page.getByRole("button", { name: "Start burst" })).toBeHidden();

    await other.page.getByRole("tab", { name: "Storage" }).click();
    await expect(other.page.getByText("Only owners can change retention.")).toBeVisible();
    await expect(other.page.getByRole("button", { name: "Save retention" })).toBeHidden();

    await other.page.getByRole("tab", { name: "Symbols" }).click();
    await expect(other.page.getByText("You cannot write to any project here.")).toBeVisible();
    await expect(other.page.getByRole("button", { name: "Make token" })).toBeHidden();
  } finally {
    await other.close();
  }
});

test("a data tab catches up when an owner is made a member while it is open", async ({
  page,
  auth,
  browser,
}) => {
  const { org } = await orgWithProject(page, auth);
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    await roleByApi(page, auth, org, other.who.username, "owner");
    await other.page.goto(dataPage(auth, org, "collection"));
    await expect(other.page.getByTitle("Your role")).toHaveText("Owner");
    await expect(other.page.getByRole("link", { name: "Single sign-on" })).toBeVisible();

    await roleByApi(page, auth, org, other.who.username, "member");
    await other.page.getByLabel("Pattern").fill(unique("late-"));
    await other.page.getByRole("button", { name: "Add rule" }).click();
    await expect(
      other.page
        .getByRole("region", { name: "Notifications" })
        .getByText("Your access may have changed."),
    ).toBeVisible();
    await expect(other.page.getByTitle("Your role")).toHaveText("Member");
    await expect(other.page.getByRole("link", { name: "Single sign-on" })).toBeHidden();
    await expect(other.page.getByText("Only owners can change routing rules.")).toBeVisible();
    await expect(other.page.getByRole("button", { name: "Add rule" })).toBeHidden();

    // Storage keeps its own copy of the settings; it catches up too.
    await roleByApi(page, auth, org, other.who.username, "owner");
    await other.page.goto(dataPage(auth, org, "storage"));
    await expect(other.page.getByRole("button", { name: "Save retention" })).toBeVisible();
    await roleByApi(page, auth, org, other.who.username, "member");
    await other.page.getByRole("button", { name: "Save retention" }).click();
    await expect(other.page.getByText("Only owners can change retention.")).toBeVisible();
    await expect(other.page.getByRole("button", { name: "Save retention" })).toBeHidden();
  } finally {
    await other.close();
  }
});

test("recording: change a policy, and start a burst on a live agent", async ({ page, auth }) => {
  const { org, projectName } = await orgWithProject(page, auth);
  await page.goto(dataPage(auth, org, "collection"));
  const detail = page.getByLabel(`Detail for ${projectName} in prod`);
  await expect(detail).toHaveValue("prod");
  await detail.selectOption("dev");
  await expect
    .poll(async () => {
      const answer = await page.request.get(`${auth.origin}/api/data/recording?org=${org}`);
      return ((await answer.json()) as { policies: { preset: string }[] }).policies[0]?.preset;
    })
    .toBe("dev");

  // With no machines running, a burst has nothing to record.
  await page.getByRole("button", { name: "Start burst" }).click();
  await expect(
    page.getByRole("alert").filter({ hasText: "No live eligible machines matched this burst." }),
  ).toBeVisible();
  await page.getByLabel("Minutes").fill("90");
  await page.getByRole("button", { name: "Start burst" }).click();
  await expect(
    page.getByRole("alert").filter({ hasText: "A burst lasts between 1 and 60 minutes." }),
  ).toBeVisible();

  const agent = await startAgent(page, auth, org);
  try {
    await page.getByLabel("Minutes").fill("2");
    await page.getByRole("button", { name: "Start burst" }).click();
    const bursts = page.getByRole("list", { name: "Bursts" }).getByRole("listitem");
    await expect(bursts).toHaveCount(1);
    await expect(bursts).toContainText(`${projectName}: dev on 1 machine`);
    await expect(bursts).toContainText("Running until");
    await expect(bursts.getByRole("link", { name: "Open investigation" })).toHaveAttribute(
      "href",
      /^\/app\/dashboards\/sessions\/\d+$/u,
    );
  } finally {
    await agent.stop();
  }
});

test("privacy: the preview redacts live, a bad regex is explained, rules save", async ({
  page,
  auth,
}) => {
  const { org } = await orgWithProject(page, auth);
  await page.goto(dataPage(auth, org, "privacy"));
  await expect(page.getByText("No rules of your own yet.")).toBeVisible();
  await expect(page.getByLabel("card numbers (always on)")).toBeChecked();
  await expect(page.getByLabel("card numbers (always on)")).toBeDisabled();

  const sanitized = page.getByLabel("Sanitized text");
  await page.getByLabel("Sample text").fill("tenant cust_998877 ok");
  await expect(sanitized).toHaveText("tenant cust_998877 ok");
  await expect(page.getByText("No rule matched.")).toBeVisible();

  await page.getByLabel("Field", { exact: true }).selectOption("process.args");
  await page.getByLabel("Regex").fill("cust_[0-9]+");
  await expect(sanitized).not.toContainText("cust_998877");
  await expect(sanitized).toContainText("tenant ");
  await expect(page.getByText(/^Matched draft rule \(1\)\.$/u)).toBeVisible();

  await page.getByLabel("Regex").fill("cust_(");
  await expect(
    page.getByRole("alert").filter({ hasText: "Invalid draft sanitizer rule or regex pattern." }),
  ).toBeVisible();
  await expect(sanitized).toBeHidden();

  // Saving a bad rule is refused too, and nothing is kept.
  await page.getByLabel("Rule name").fill("customer IDs");
  await page.getByRole("button", { name: "Add rule" }).click();
  await expect(
    page.getByRole("alert").filter({ hasText: "Invalid sanitizer rule or regex pattern." }),
  ).toBeVisible();

  await page.getByLabel("Regex").fill("cust_[0-9]+");
  await page.getByRole("button", { name: "Add rule" }).click();
  const rules = page.getByRole("list", { name: "Privacy rules" }).getByRole("listitem");
  await expect(rules).toHaveCount(1);
  await expect(rules).toContainText("customer IDs");

  // The saved rule now applies without a draft.
  await page.getByLabel("Sample text").fill("cust_1 and cust_2");
  await expect(page.getByText(/^Matched customer IDs \(2\)\.$/u)).toBeVisible();

  await page.getByLabel("email addresses", { exact: true }).check();
  await expect
    .poll(async () => {
      const answer = await page.request.get(`${auth.origin}/api/data/privacy?org=${org}`);
      const found = (await answer.json()) as { builtins: { name: string; enabled: boolean }[] };
      return found.builtins.find((each) => each.name === "email addresses")?.enabled;
    })
    .toBe(true);

  await page.getByRole("button", { name: "Delete rule customer IDs" }).click();
  await page
    .getByRole("dialog", { name: "Delete privacy rule?" })
    .getByRole("button", { name: "Delete" })
    .click();
  await expect(page.getByText("No rules of your own yet.")).toBeVisible();
  // The preview runs again without the deleted rule.
  await expect(page.getByText("No rule matched.")).toBeVisible();
  await expect(sanitized).toHaveText("cust_1 and cust_2");
});

test("storage: investigation retention saves, and detail and summaries are fixed", async ({
  page,
  auth,
}) => {
  const { org } = await orgWithProject(page, auth);
  await page.goto(dataPage(auth, org, "storage"));
  const retention = page.getByRole("region", { name: "Retention" });
  await expect(retention.getByText("7 days")).toBeVisible();
  await expect(retention.getByText("13 months")).toBeVisible();
  await expect(page.getByLabel("Full detail (days)")).toHaveCount(0);
  await expect(page.getByRole("meter", { name: "Pinned storage used" })).toBeVisible();

  const sessions = page.getByLabel("Investigations (days)");
  // Not the default, so a save that changed nothing cannot pass.
  await expect(sessions).not.toHaveValue("21");
  await sessions.fill("21");
  await page.getByRole("button", { name: "Save retention" }).click();
  await expect(retention.getByRole("status")).toHaveText("Saved");
  await page.reload();
  await expect(sessions).toHaveValue("21");

  await sessions.fill("400");
  await page.getByRole("button", { name: "Save retention" }).click();
  await expect(
    page
      .getByRole("alert")
      .filter({ hasText: "Investigation retention must be a whole number from 1 to 365." }),
  ).toBeVisible();
  // services refuses it too, and refuses any change to detail retention.
  for (const data of [
    { orgId: org, sessionDays: 400 },
    { orgId: org, detailDays: 21 },
  ]) {
    const refused = await page.request.patch(`${auth.origin}/api/data/storage`, { data });
    expect(refused.status(), JSON.stringify(data)).toBeGreaterThanOrEqual(400);
    expect(refused.status(), JSON.stringify(data)).toBeLessThan(500);
  }
  await page.reload();
  await expect(sessions).toHaveValue("21");
  await expect(retention.getByText("7 days")).toBeVisible();
});

test("symbols: make a CI upload token, see it once, revoke it", async ({ page, auth }) => {
  const { org, projectName } = await orgWithProject(page, auth);
  await page.goto(dataPage(auth, org, "symbols"));
  await expect(page.getByText("No builds seen yet")).toBeVisible();
  await expect(page.getByText("No upload tokens.")).toBeVisible();

  // services wants a name.
  await page.getByRole("button", { name: "Make token" }).click();
  await expect(page.getByRole("alert").filter({ hasText: "Name must be 1 to 64" })).toBeVisible();

  const name = unique("CI ");
  await page.getByLabel("Token name").fill(name);
  await page.getByLabel("Project", { exact: true }).selectOption({ label: projectName });
  await page.getByRole("button", { name: "Make token" }).click();
  const secret = (await page.getByLabel("Upload token", { exact: true }).textContent()) ?? "";
  expect(secret.length).toBeGreaterThan(20);
  const tokens = page.getByRole("list", { name: "Upload tokens" }).getByRole("listitem");
  await expect(tokens).toHaveCount(1);
  await expect(tokens).toContainText(name);
  await expect(tokens).toContainText(projectName);
  // The list shows only a prefix of the secret.
  await expect(tokens).not.toContainText(secret);
  // Done takes the secret off the page.
  await page.getByRole("button", { name: "Done" }).click();
  await expect(page.getByLabel("Upload token", { exact: true })).toBeHidden();
  await expect(page.locator("body")).not.toContainText(secret);

  await page.getByRole("button", { name: `Revoke ${name}` }).click();
  await page
    .getByRole("dialog", { name: "Revoke upload token?" })
    .getByRole("button", { name: "Revoke" })
    .click();
  await expect(page.getByText("No upload tokens.")).toBeVisible();
  const listed = (await (
    await page.request.get(`${auth.origin}/api/data/symbols?org=${org}`)
  ).json()) as { tokens: unknown[] };
  expect(listed.tokens).toEqual([]);
});

test("symbols: a project deleted under the page is dropped from the picker", async ({
  page,
  auth,
}) => {
  const { org, projectName } = await orgWithProject(page, auth);
  const goneName = unique("Gone ");
  const gone = await projectByApi(page, auth, org, goneName);
  await page.goto(dataPage(auth, org, "symbols"));
  const picker = page.getByLabel("Project", { exact: true });
  await picker.selectOption({ label: goneName });
  const deleted = await page.request.delete(`${auth.origin}/api/projects/${gone}`);
  expect(deleted.status(), await deleted.text()).toBe(204);

  await page.getByLabel("Token name").fill(unique("CI "));
  await page.getByRole("button", { name: "Make token" }).click();
  await expect(page.getByText("Your access may have changed.")).toBeVisible();
  await expect(picker.getByRole("option")).toHaveText([projectName]);
  // The next try goes to the project the picker shows.
  await page.getByRole("button", { name: "Make token" }).click();
  await expect(page.getByLabel("Upload token", { exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "Upload tokens" })).toContainText(projectName);
});

test("Projects uses Home filters, opens details explicitly and defaults creation to the selected team", async ({
  page,
  auth,
}) => {
  const { org, project, projectName } = await orgWithProject(page, auth);
  await page.goto(`${auth.origin}/app?owner=${org}`);
  const home = page.getByRole("navigation", { name: "Main" });
  await home.getByRole("link", { name: "Projects" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/projects?owner=${org}`);
  const list = page.getByRole("list", { name: "Projects" });
  await expect(list.getByRole("link", { name: new RegExp(projectName, "u") })).toHaveAttribute(
    "href",
    `/app/projects/${project}`,
  );
  const search = page.getByPlaceholder("Filter projects…");
  await search.fill("does-not-match");
  await expect(page.getByText(/No matches/u)).toBeVisible();
  await search.fill(projectName);
  await expect(list.getByRole("link")).toHaveCount(1);
  await page.getByRole("button", { name: "+ New project" }).click();
  const dialog = page.getByRole("dialog", { name: "New project" });
  await expect(dialog.getByLabel("Owner")).toHaveValue(String(org));
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await list.getByRole("link").click();
  await expect(page.getByRole("heading", { level: 1, name: projectName })).toBeVisible();
  await expect(home.locator("[aria-current]")).toHaveText("Projects");
  await page.goBack();
  await expect(search).toHaveValue(projectName);
  await page.getByLabel("Organization", { exact: true }).selectOption("0");
  await expect(page.getByText(projectName)).toHaveCount(0);
});

test("Overview groups rename and confirmed deletion in Settings", async ({ page, auth }) => {
  const { project, projectName } = await orgWithProject(page, auth);
  await page.goto(`${auth.origin}/app/projects/${project}`);
  const tabs = page.getByRole("navigation", { name: "Project sections" });
  await expect(tabs.getByRole("link")).toHaveText(["Overview", "Collection", "Symbols"]);
  const explore = page.getByRole("link", { name: "Explore live data" });
  await expect(explore).toHaveAttribute("href", new RegExp(`[?&]project=${project}(&|$)`, "u"));
  const settings = page.getByRole("region", { name: "Settings", exact: true });
  const name = settings.getByLabel("Project name");
  await expect(name).toHaveValue(projectName);
  await name.fill("Renamed project");
  await settings.getByRole("button", { name: "Save" }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Renamed project");
  const remove = settings.getByRole("button", { name: "Delete project" });
  await remove.click();
  const dialog = page.getByRole("dialog", { name: "Delete project?" });
  const confirmation = dialog.getByLabel("Type Renamed project to confirm");
  const confirm = dialog.getByRole("button", { name: "Delete", exact: true });
  await expect(confirmation).toBeFocused();
  await expect(confirm).toBeDisabled();
  for (const wrong of [projectName, "Renamed", "renamed project", "Renamed project "]) {
    await confirmation.fill(wrong);
    await expect(confirm).toBeDisabled();
  }
  await confirmation.press("Enter");
  await expect(dialog).toBeVisible();
  await confirmation.fill("Renamed project");
  await expect(confirm).toBeEnabled();
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await remove.click();
  await expect(confirmation).toHaveValue("");
  await expect(confirm).toBeDisabled();
  await confirmation.fill("Renamed project");
  await confirm.click();
  await expect(page).toHaveURL(`${auth.origin}/app/projects`);
  await page.goto(`${auth.origin}/app/projects/${project}`);
  await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
});

test("personal projects return to Home and workspace policies live under Account", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/projects`);
  await page.getByRole("button", { name: "+ New project" }).click();
  const dialog = page.getByRole("dialog", { name: "New project" });
  await dialog.getByLabel("Project name").fill("payments");
  await dialog.getByRole("button", { name: "Create project" }).click();
  await expect(page.getByRole("heading", { name: "payments", level: 1 })).toBeVisible();
  await page.getByRole("link", { name: "Collection" }).click();
  // Overview has a Pattern field of its own, and stays up until Collection has loaded.
  const rules = page.getByRole("region", { name: "Routing rules" });
  await expect(rules).toBeVisible();
  const pattern = unique("mine-");
  const trail = page.getByRole("navigation", { name: "Breadcrumb" });
  await expect(trail.getByRole("link")).toHaveText(["Projects"]);
  const tabs = page.getByRole("navigation", { name: "Project sections" });
  await expect(tabs.locator('[aria-current="page"]')).toHaveText("Collection");
  await rules.getByLabel("Pattern").fill(pattern);
  await rules.getByRole("button", { name: "Add rule" }).click();
  await expect(
    rules.getByRole("list", { name: "Routing rules" }).getByRole("listitem"),
  ).toContainText(pattern);
  await tabs.getByRole("link", { name: "Overview" }).click();
  await expect(tabs.locator('[aria-current="page"]')).toHaveText("Overview");
  await trail.getByRole("link", { name: "Projects" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/projects`);
  await expect(page.getByRole("list", { name: "Projects" })).toContainText("payments");
  await page.goto(`${auth.origin}/app/account`);
  await page.getByRole("link", { name: "Personal workspace" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/account/workspace`);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Account");
  await page.getByRole("tab", { name: "Storage" }).click();
  await expect(page.getByLabel("Investigations (days)")).toBeVisible();
});
