import { spawn } from "node:child_process";
import { mkdir } from "node:fs/promises";
import * as path from "node:path";
import { createInterface } from "node:readline";

import type { Browser, BrowserContext, Page, Request } from "@playwright/test";

import { type AuthApp, authApp, expect, signedIn, test as authTest } from "./accounts";
import { fleetOfOne } from "./agents";
import { themedProblems } from "./audit";
import { AUDIT_PAGES, type AuditPage, REDIRECTS } from "./audit-pages";
import { fixture } from "./drawings";
import { recordingFleet } from "./fleet";
import { orgByApi, projectByApi } from "./orgs";
import {
  capture,
  createProject,
  type LocalApp,
  localApp,
  skipServices,
  unique,
  uploadCapture,
  VIEWPORTS,
} from "./support";

/**
 * Every page in AUDIT_PAGES at desktop, tablet, and phone, in light and dark: axe, overflow,
 * clipped labels, tap targets on touch sizes, and a Tab walk in each theme. Set AUDIT_SHOTS to a directory
 * to save a screenshot of each.
 */

type State = Awaited<ReturnType<BrowserContext["storageState"]>>;

interface World {
  origin: string;
  state: State | null;
  values: Record<string, string>;
  stop(): Promise<void>;
}

/** Opens a context, runs `make` in it, and keeps its cookies for the audit's pages. */
async function world(
  browser: Browser,
  origin: string,
  make: (page: Page) => Promise<Record<string, string>>,
  stop: () => Promise<void> = async () => {},
): Promise<World> {
  const context = await browser.newContext({ viewport: VIEWPORTS.desktop });
  try {
    const values = await make(await context.newPage());
    return { origin, state: await context.storageState(), values, stop };
  } catch (error) {
    await stop();
    throw error;
  } finally {
    await context.close();
  }
}

async function stopped(app: LocalApp, page: Page) {
  await page.goto(app.control);
  await page.getByRole("tab", { name: "Breakpoints" }).click();
  const box = page.getByRole("textbox", { name: "Function to break in" });
  await box.fill("breakpoint_target");
  await box.press("Enter");
  await page
    .getByRole("toolbar", { name: "Run controls" })
    .getByRole("button", { name: "Start", exact: true })
    .click();
  await expect(page.locator("main output").first()).toContainText("Stopped");
  return {};
}

/** Saves the live workspace once it shows data, then starts a session from it. */
async function savedViews(page: Page, app: AuthApp, org: number) {
  await page.goto(`${app.origin}/app/profiler/live?org=${org}&range=15m`);
  await expect(page.getByRole("application", { name: "Fleet flamegraph" })).toBeVisible({
    timeout: 30_000,
  });
  const file = async (item: string) => {
    await page.getByRole("button", { name: "File", exact: true }).click();
    await page.getByRole("menuitem", { name: item }).click();
  };
  await file("Save as a new dashboard…");
  const dialog = page.getByRole("dialog", { name: "Save as a dashboard" });
  await dialog.getByLabel("Name").fill(unique("Audit "));
  await dialog.getByRole("button", { name: "Save dashboard" }).click();
  await expect(page).toHaveURL(/\/dashboards\/\d+\?/u);
  const dashboard = /dashboards\/(\d+)/u.exec(page.url())?.[1] ?? "";
  await file("Start an investigation session");
  await expect(page).toHaveURL(/\/sessions\/\d+\?/u);
  const session = /sessions\/(\d+)/u.exec(page.url())?.[1] ?? "";
  return { dashboard, session };
}

/** The `attach` test program, stopped on stdin until it is killed. */
async function attachTarget() {
  const child = spawn(fixture("attach"), [], { stdio: ["pipe", "pipe", "ignore"] });
  await new Promise<void>((ready, failed) => {
    createInterface({ input: child.stdout }).on("line", (line) => {
      if (line === "READY") {
        ready();
      }
    });
    child.on("error", failed);
    child.on("exit", (code) => failed(new Error(`attach exited with ${code} before READY`)));
  });
  return child;
}

const test = authTest.extend<
  Record<never, never>,
  {
    debugging: World;
    profiling: World;
    owner: World;
    fleet: World;
    remote: World;
    signedOut: World;
  }
>({
  debugging: [
    async ({ browser }, use) => {
      const app = await localApp([fixture("basic")]);
      await use(await world(browser, app.origin, (page) => stopped(app, page), app.stop));
      await app.stop();
    },
    { scope: "worker", timeout: 30_000 },
  ],
  profiling: [
    async ({ browser }, use) => {
      const app = await localApp([capture("shop-base.usprof"), capture("shop-head.usprof")]);
      const made = await world(browser, app.origin, async (page) => {
        await page.goto(app.control);
        return {};
      });
      await use(made);
      await app.stop();
    },
    { scope: "worker", timeout: 30_000 },
  ],
  owner: [
    async ({ browser, auth }, use) => {
      const made = await world(browser, auth.origin, async (page) => {
        await signedIn(page, auth);
        const project = await createProject(page, auth.origin);
        const org = await orgByApi(page, auth, unique("Audit "));
        const id = await uploadCapture(page, auth.origin, capture("shop-head.usprof"));
        const started = await page.request.post(`${auth.origin}/api/cli/login/start`, {
          data: { label: "audit" },
        });
        const { user_code: code } = (await started.json()) as { user_code: string };
        return { org: String(org), project: String(project), capture: String(id), code };
      });
      await use(made);
    },
    { scope: "worker", timeout: 30_000 },
  ],
  fleet: [
    async ({ browser, auth }, use) => {
      const running: { fleet?: Awaited<ReturnType<typeof recordingFleet>> } = {};
      const made = await world(
        browser,
        auth.origin,
        async (page) => {
          const fleet = await recordingFleet(page, auth);
          running.fleet = fleet;
          const listed = await page.request.get(
            `${auth.origin}/api/fleet/machines?org=${fleet.org}`,
          );
          const machine = ((await listed.json()) as { machines: { id: number }[] }).machines[0]?.id;
          expect(machine).toBeDefined();
          return {
            org: String(fleet.org),
            machine: String(machine),
            ...(await savedViews(page, auth, fleet.org)),
          };
        },
        async () => {
          await running.fleet?.stop();
        },
      );
      await use(made);
      await made.stop();
    },
    { scope: "worker", timeout: 60_000 },
  ],
  remote: [
    async ({ browser }, use) => {
      // The shared services ends a session seconds after its last page or request, and the
      // audit reloads the page nine times over a minute, so this one waits far longer.
      const app = await authApp([
        "--remote-debug-idle-secs",
        "300",
        "--remote-debug-grace-secs",
        "300",
      ]);
      const program = await attachTarget();
      const running: { fleet?: Awaited<ReturnType<typeof fleetOfOne>> } = {};
      const stop = async () => {
        program.kill("SIGKILL");
        await running.fleet?.agent.stop();
        await app.stop();
      };
      const made = await world(
        browser,
        app.origin,
        async (page) => {
          const fleet = await fleetOfOne(page, app, { MICROSCOPE_DEBUG_ALLOW: "true" });
          running.fleet = fleet;
          const project = await projectByApi(page, app, fleet.org, unique("audit-"));
          const started = await page.request.post(`${app.origin}/api/debug/sessions`, {
            data: { machine: fleet.machine.id, project, pid: program.pid },
          });
          expect(started.status(), await started.text()).toBe(201);
          return { remote: String(((await started.json()) as { id: number }).id) };
        },
        stop,
      );
      await use(made);
      await made.stop();
    },
    { scope: "worker", timeout: 60_000 },
  ],
  signedOut: [
    async ({ auth }, use) => {
      await use({ origin: auth.origin, state: null, values: {}, stop: async () => {} });
    },
    { scope: "worker" },
  ],
});

/** Which set-up world a page opens in. */
function worldOf(
  entry: AuditPage,
): "debugging" | "profiling" | "owner" | "fleet" | "remote" | "signedOut" {
  if (entry.remote) {
    return "remote";
  }
  if (entry.mode === "local") {
    return entry.path.startsWith("/app/profiler/local") ? "profiling" : "debugging";
  }
  if (entry.as === "signed-out") {
    return "signedOut";
  }
  return entry.agent ? "fleet" : "owner";
}

/** The live stream stays open as long as a live workspace is, so it never counts as busy. */
const LIVE_STREAM = "/api/query/stream";

/**
 * The page's API requests still waiting on an answer, other than the live stream. An answer
 * can restyle the page, so the audit waits for them. Playwright's networkidle never comes on a
 * live workspace, whose stream does not end. Only fetches count: in Chromium a Worker's own
 * script never reports finishing.
 */
function inFlight(page: Page): () => string[] {
  const open = new Set<Request>();
  page.on("request", (request) => {
    const api = request.resourceType() === "fetch" || request.resourceType() === "xhr";
    if (api && !new URL(request.url()).pathname.startsWith(LIVE_STREAM)) {
      open.add(request);
    }
  });
  const done = (request: Request) => open.delete(request);
  page.on("requestfinished", done);
  page.on("requestfailed", done);
  return () => [...open].map((request) => `${request.method()} ${request.url()}`);
}

async function settle(page: Page, entry: AuditPage, busy: () => string[]) {
  if (entry.ready) {
    // Attached, not visible: a phone shows one pane, but every pane renders.
    await expect(page.getByText(entry.ready).first()).toBeAttached({ timeout: 15_000 });
  } else {
    await expect(page.getByRole("heading", { level: 1 }).first()).toBeVisible();
  }
  await page.waitForFunction(() => !document.querySelector("[aria-busy=true]"));
  await expect.poll(busy).toEqual([]);
  await page.evaluate(
    () =>
      new Promise<void>((done) => {
        requestAnimationFrame(() => requestAnimationFrame(() => done()));
      }),
  );
  await page.evaluate(() => document.fonts.ready);
}

const slug = (entry: AuditPage) =>
  `${entry.mode}${entry.path.replace(/\?.*/u, "").replaceAll(/[^a-z0-9]+/gu, "-")}`.replace(
    /-$/u,
    "",
  );

async function audit(browser: Browser, made: World, entry: AuditPage, browserName: string) {
  const context = await browser.newContext(made.state ? { storageState: made.state } : {});
  const page = await context.newPage();
  const busy = inFlight(page);
  const url = entry.path.replaceAll(/\{([a-z]+)\}/gu, (_, key: string) => {
    const value = made.values[key];
    if (value === undefined) {
      throw new Error(`${entry.path} needs ${key}, which its world does not set up`);
    }
    return value;
  });
  const shots = process.env.AUDIT_SHOTS;
  const problems: string[] = [];
  try {
    for (const [size, viewport] of Object.entries(VIEWPORTS)) {
      await page.setViewportSize(viewport);
      await page.emulateMedia({ colorScheme: "light" });
      await page.goto(`${made.origin}${url}`);
      await settle(page, entry, busy);
      const found = await themedProblems(page, size !== "desktop", async (theme) => {
        if (shots) {
          await mkdir(shots, { recursive: true });
          await page.screenshot({
            path: path.join(shots, `${slug(entry)}-${size}-${theme}-${browserName}.png`),
          });
        }
      });
      problems.push(...found.map((each) => `${size} ${each}`));
    }
  } finally {
    await context.close();
  }
  expect(problems).toEqual([]);
}

test.describe.configure({ timeout: 60_000 });

const title = (entry: AuditPage) => `${entry.mode} ${entry.path} passes the viewport audit`;

/** Declares one page's test, asking only for the world it needs. */
function auditTest(entry: AuditPage) {
  const where = worldOf(entry);
  if (entry.mode === "cloud" && skipServices) {
    test.skip(title(entry), () => {});
    return;
  }
  if (where === "debugging") {
    test(title(entry), async ({ browser, browserName, debugging }) => {
      await audit(browser, debugging, entry, browserName);
    });
  } else if (where === "profiling") {
    test(title(entry), async ({ browser, browserName, profiling }) => {
      await audit(browser, profiling, entry, browserName);
    });
  } else if (where === "owner") {
    test(title(entry), async ({ browser, browserName, owner }) => {
      await audit(browser, owner, entry, browserName);
    });
  } else if (where === "fleet") {
    test(title(entry), async ({ browser, browserName, fleet }) => {
      await audit(browser, fleet, entry, browserName);
    });
  } else if (where === "remote") {
    test(title(entry), async ({ browser, browserName, remote }) => {
      await audit(browser, remote, entry, browserName);
    });
  } else {
    test(title(entry), async ({ browser, browserName, signedOut }) => {
      await audit(browser, signedOut, entry, browserName);
    });
  }
}

/**
 * Opens a route REDIRECTS lists and checks it lands where the list says. It navigates in the
 * app, since a cloud deployment serves the app only under /app.
 */
async function redirects(browser: Browser, made: World, route: string, lands: string) {
  const context = await browser.newContext(made.state ? { storageState: made.state } : {});
  try {
    const page = await context.newPage();
    await page.goto(`${made.origin}/app/nowhere`);
    await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
    await page.evaluate((to) => {
      history.pushState(null, "", to);
      dispatchEvent(new PopStateEvent("popstate"));
    }, route);
    await expect.poll(() => new URL(page.url()).pathname).toBe(lands);
  } finally {
    await context.close();
  }
}

for (const { route, mode, lands } of REDIRECTS) {
  const name = `${mode} ${route} redirects to ${lands}`;
  if (mode === "local") {
    test(name, async ({ browser, debugging }) => {
      await redirects(browser, debugging, route, lands);
    });
  } else if (skipServices) {
    test.skip(name, () => {});
  } else {
    test(name, async ({ browser, owner }) => {
      await redirects(browser, owner, route, lands);
    });
  }
}

// Each world is its own fixture, named in the test's signature, so a local page never starts
// services. The agent's pages share one worker, so the suite runs one recording agent per
// browser rather than one per worker.
for (const entry of AUDIT_PAGES.filter((each) => !each.agent)) {
  auditTest(entry);
}
test.describe("pages with a recording agent", () => {
  test.describe.configure({ mode: "default" });
  for (const entry of AUDIT_PAGES.filter((each) => each.agent)) {
    auditTest(entry);
  }
});
