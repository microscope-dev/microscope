import { type ChildProcess, spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";

import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { join, linesOf, orgByApi, projectByApi, someoneElse } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  microscopeBinary,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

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
  await expect
    .poll(
      async () => {
        const answer = await page.request.get(`${app.origin}/api/data/recording?org=${org}`);
        return ((await answer.json()) as { machines: unknown[] }).machines.length;
      },
      { timeout: 10_000, message: `agent never went live: ${log.join("")}` },
    )
    .toBe(1);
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
  await page.goto(dataPage(auth, org, "services"));
  await expect(page.getByRole("tab", { name: "Services", selected: true })).toBeVisible();
  await expect(page.getByText("No rules. Agents record what they are told to.")).toBeVisible();
  await expect(page.getByText("Nothing unassigned")).toBeVisible();

  const pattern = unique("api-");
  await page.getByLabel("Pattern").fill(`${pattern}*`);
  await page.getByLabel("Into project").selectOption({ label: projectName });
  await page.getByLabel("As service").fill("api");
  await page.getByRole("button", { name: "Add rule" }).click();
  const rules = page.getByRole("list", { name: "Routing rules" }).getByRole("listitem");
  await expect(rules).toHaveCount(1);
  await expect(rules).toContainText(`Process name matches ${pattern}*`);
  await expect(rules).toContainText(`Recorded into ${projectName} as api`);

  await page.getByLabel("Pattern").fill("bash");
  await page.getByLabel("Then").selectOption("exclude");
  await expect(page.getByLabel("Into project")).toBeHidden();
  await page.getByRole("button", { name: "Add rule" }).click();
  await expect(rules).toHaveCount(2);
  await expect(rules.nth(1)).toContainText("Never recorded");

  // It is what services has, not just what the page drew.
  await page.reload();
  await expect(rules).toHaveCount(2);
  await page.getByRole("button", { name: `Delete rule ${pattern}*` }).click();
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
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    await other.page.goto(dataPage(auth, org, "services"));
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
  } finally {
    await other.close();
  }
});

test("recording: change a policy, and start a burst on a live agent", async ({ page, auth }) => {
  const { org, projectName } = await orgWithProject(page, auth);
  await page.goto(dataPage(auth, org, "recording"));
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
    await expect(bursts.getByRole("link", { name: "Open session" })).toHaveAttribute(
      "href",
      /^\/app\/profiler\/sessions\/\d+$/u,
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
  await expect(page.getByText("No rules of your own yet.")).toBeVisible();
});

test("storage: retention saves, and out-of-range values are refused", async ({ page, auth }) => {
  const { org } = await orgWithProject(page, auth);
  await page.goto(dataPage(auth, org, "storage"));
  const detail = page.getByLabel("Full detail (days)");
  // Not the default, so a save that changed nothing cannot pass.
  await expect(detail).not.toHaveValue("21");
  await expect(page.getByRole("meter", { name: "Pinned storage used" })).toBeVisible();

  await detail.fill("21");
  await page.getByLabel("Summaries (months)").fill("6");
  await page.getByRole("button", { name: "Save retention" }).click();
  await expect(page.getByText("Retention saved.")).toBeVisible();
  await page.reload();
  await expect(detail).toHaveValue("21");
  await expect(page.getByLabel("Summaries (months)")).toHaveValue("6");

  await detail.fill("400");
  await page.getByRole("button", { name: "Save retention" }).click();
  await expect(
    page
      .getByRole("alert")
      .filter({ hasText: "Detail retention must be a whole number from 1 to 365." }),
  ).toBeVisible();
  // services refuses it too, for anyone who skips the page.
  const refused = await page.request.patch(`${auth.origin}/api/data/storage`, {
    data: { orgId: org, detailDays: 400 },
  });
  expect(refused.status()).toBe(400);
  await page.reload();
  await expect(detail).toHaveValue("21");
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

  await page.reload();
  await expect(page.getByLabel("Upload token", { exact: true })).toBeHidden();
  await page.getByRole("button", { name: `Revoke ${name}` }).click();
  await expect(page.getByText("No upload tokens.")).toBeVisible();
  const listed = (await (
    await page.request.get(`${auth.origin}/api/data/symbols?org=${org}`)
  ).json()) as { tokens: unknown[] };
  expect(listed.tokens).toEqual([]);
});

test("your own account has the same data pages", async ({ page, auth }) => {
  await signedIn(page, auth);
  await page.goto(`${auth.origin}/app/account/data/services`);
  await expect(page.getByRole("link", { name: "Data" })).toHaveAttribute("aria-current", "page");
  const pattern = unique("mine-");
  await page.getByLabel("Pattern").fill(pattern);
  await page.getByRole("button", { name: "Add rule" }).click();
  await expect(
    page.getByRole("list", { name: "Routing rules" }).getByRole("listitem"),
  ).toContainText(pattern);
  await page.getByRole("tab", { name: "Storage" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/account/data/storage`);
  await expect(page.getByLabel("Full detail (days)")).toBeVisible();
  await page.goto(`${auth.origin}/app/account/data/nonsense`);
  await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
});

for (const name of ["desktop", "phone"] as const) {
  test(`${name}: every data tab fits and passes axe`, async ({ page, auth }) => {
    await page.setViewportSize(VIEWPORTS[name]);
    const { org } = await orgWithProject(page, auth);
    await projectByApi(page, auth, org, "payments");
    await page.request.post(`${auth.origin}/api/data/rules`, {
      data: {
        orgId: org,
        kind: "image",
        pattern: "registry.example/a-long-image-name:*",
        action: "exclude",
      },
    });
    for (const [tab, ready] of [
      ["services", "Routing rules"],
      ["recording", "Bursts"],
      ["privacy", "Your rules"],
      ["storage", "Retention"],
      ["symbols", "CI upload tokens"],
    ] as const) {
      await page.goto(dataPage(auth, org, tab));
      await expect(page.getByRole("region", { name: ready })).toBeVisible();
      if (tab === "recording") {
        expect(await linesOf(page, "payments")).toBe(1);
        await expect(page.getByText("No machines are running yet")).toBeVisible();
      }
      await expectAccessible(page);
      await expectNoHorizontalOverflow(page);
    }
  });
}
