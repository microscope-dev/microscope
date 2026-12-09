import { memoryHistory } from "@solidjs/router";
import { afterEach, expect, test, vi } from "vitest";
import { type Locator, page } from "vitest/browser";

import { App } from "../src/App";
import { profilerAt } from "../src/links";
import { VISIT_DWELL_MS } from "../src/shell/Shell";
import { expectAccessible, render } from "./render";

const LOADS = { timeout: 2500 };
const NOW = Math.floor(Date.now() / 1000);

const FEATURES = {
  email: false,
  totp: false,
  passkeys: false,
  agents: true,
  invite_only: false,
  sso: { google: false, github: false, saml: false },
};

interface Group {
  environment: string;
  live: number;
  quiet?: number;
  stopped?: number;
  enrolled_24h?: number;
}

const overview = (org: number, groups: Group[]) => {
  const full = groups.map((each) => ({
    value: null,
    quiet: 0,
    stopped: 0,
    enrolled_24h: 0,
    went_quiet_24h: 0,
    stopped_24h: 0,
    live_min_7d: 0,
    live_max_7d: 0,
    ...each,
  }));
  const sum = (key: "live" | "quiet" | "stopped") =>
    full.reduce((total, each) => total + each[key], 0);
  return {
    org_id: org,
    role: "owner",
    agents_on: true,
    total: { live: sum("live"), quiet: sum("quiet"), stopped: sum("stopped"), revoked: 0 },
    groups: full,
    environments: full.map((each) => each.environment),
    tags: {},
  };
};

const session = (id: number, org: number, opened: number, extra: object = {}) => ({
  id,
  orgId: org,
  projectId: null,
  captureId: null,
  ownerUsername: "ada",
  isOwner: true,
  name: null,
  layout: {},
  scope: {},
  keptAt: null,
  pinStatus: "none",
  pinnedBytes: 0,
  expiresAt: null,
  lastOpenedAt: NOW - opened,
  createdAt: NOW - 86_400,
  locked: false,
  ...extra,
});

const STORAGE = { pinnedBytes: 0, pinCapBytes: 1, detailDays: 1, sessionDays: 7 };

/** What services answers. Anything left out of `answers` is 404. */
type Answers = Record<string, unknown>;

function serve(answers: Answers) {
  const posted: { path: string; body: unknown }[] = [];
  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const raw = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const url = new URL(raw, window.location.origin);
    const path = `${url.pathname}${url.search}`;
    const method = init?.method ?? "GET";
    const json = (body: unknown, status = 200) => Promise.resolve(Response.json(body, { status }));
    if (method === "POST") {
      posted.push({ path, body: JSON.parse(String(init?.body ?? "null")) as unknown });
      return Promise.resolve(new Response(null, { status: 204 }));
    }
    const fixed: Answers = {
      "/api/local": { mode: "cloud" },
      "/api/features": FEATURES,
      "/api/users/me": { username: "ada", email: "ada@example.com", email_confirmed: true },
      "/api/users/me/preferences": {
        theme: "system",
        density: "compact",
        profiler_units: "percent",
      },
      ...answers,
    };
    const answer = fixed[path];
    if (answer instanceof Response) {
      return Promise.resolve(answer);
    }
    return answer === undefined ? json({ error: "not mocked" }, 404) : json(answer);
  });
  return posted;
}

const EMPTY: Answers = {
  "/api/orgs": [],
  "/api/fleet": overview(1, []),
  "/api/sessions": { orgId: 1, sessions: [], storage: STORAGE },
  "/api/debug/recent": [],
  "/api/users/me/visits": { visits: [] },
};

afterEach(() => {
  vi.restoreAllMocks();
  localStorage.clear();
});

const region = (name: string) => page.getByRole("region", { name, exact: true });

const href = (name: string, within: Locator | typeof page = page) =>
  within.getByRole("link", { name, exact: true }).element().getAttribute("href");

test("Home shows every org's fleet by environment, sessions, debugging, and recent pages", async () => {
  serve({
    "/api/orgs": [{ id: 7, name: "Acme", base_permission: "write", role: "owner" }],
    "/api/fleet?org=7": overview(7, [
      { environment: "prod", live: 40, quiet: 2, enrolled_24h: 3 },
      { environment: "staging", live: 0, stopped: 4 },
      { environment: "", live: 1 },
    ]),
    // A personal fleet with no machines stays out of the way.
    "/api/fleet": overview(1, []),
    "/api/sessions?org=7": {
      orgId: 7,
      sessions: [
        session(1, 7, 600, { name: "p99 regression", pinStatus: "pinned" }),
        session(3, 7, 7_200, { isOwner: false, ownerUsername: "grace", captureId: 9 }),
      ],
      storage: STORAGE,
    },
    "/api/sessions": {
      orgId: 1,
      sessions: [session(2, 1, 60, { name: "laptop", expiresAt: NOW + 3 * 86_400 })],
      storage: STORAGE,
    },
    "/api/debug/recent": [
      {
        id: 11,
        machine: 4,
        hostname: "api-1",
        pid: 4242,
        project: 1,
        project_name: "checkout",
        org: 7,
        started_at: NOW - 600,
        ended_at: null,
        end_reason: null,
        live: true,
      },
      {
        id: 10,
        machine: 5,
        hostname: "worker-2",
        pid: 77,
        project: 1,
        project_name: "checkout",
        org: 7,
        started_at: NOW - 9_000,
        ended_at: NOW - 7_200,
        end_reason: "detached",
        live: false,
      },
    ],
    "/api/users/me/visits": {
      visits: [
        {
          kind: "live",
          id: "",
          org: 7,
          org_name: "Acme",
          personal: false,
          name: "",
          filter: "deployment.environment:prod",
          visited_at: NOW - 60,
        },
        {
          kind: "dashboard",
          id: "fleet-overview",
          org: 7,
          org_name: "Acme",
          personal: false,
          name: "Fleet overview",
          filter: null,
          visited_at: NOW - 600,
        },
        {
          kind: "project",
          id: "2",
          org: 1,
          org_name: "Personal",
          personal: true,
          name: "services",
          filter: null,
          visited_at: NOW - 86_400,
        },
      ],
    },
  });
  render(() => <App history={memoryHistory("/app")} />);

  const fleet = region("Fleet");
  await expect.element(fleet.getByRole("region", { name: "Acme fleet" }), LOADS).toBeVisible();
  await expect.element(fleet.getByText("41 of 47 machines live")).toBeVisible();
  expect(fleet.getByRole("region", { name: "Personal fleet" }).elements()).toHaveLength(0);
  const envs = fleet.getByRole("list", { name: "Acme environments" });
  await expect.element(envs.getByRole("listitem")).toHaveLength(3);
  await expect.element(envs.getByText("Last 24 hours: 3 enrolled")).toBeVisible();
  await expect.element(envs.getByText("No environment")).toBeVisible();
  const prod = [{ key: "deployment.environment", value: "prod" }];
  expect(href("Live profile of prod in Acme", fleet)).toBe(profilerAt({ org: 7, filter: prod }));
  expect(href("Machines in prod in Acme", fleet)).toBe("/app/machines?owner=7&env=prod");
  // Machines without an environment have no tag to filter on.
  expect(href("Live profile of No environment in Acme", fleet)).toBe("/app/profiler/live?org=7");
  expect(href("Profile every environment in Acme", fleet)).toBe("/app/profiler/live?org=7");

  // Sessions from every org, most recently opened first.
  const sessions = page.getByRole("list", { name: "Profiling sessions" });
  await expect.element(sessions.getByRole("listitem")).toHaveLength(3);
  const names = sessions
    .getByRole("listitem")
    .elements()
    .map((each) => each.querySelector("a")?.textContent);
  expect(names).toStrictEqual(["laptop", "p99 regression", "Session 3"]);
  await expect.element(sessions.getByText("Expires in 3 days")).toBeVisible();
  await expect.element(sessions.getByText("Pinned")).toBeVisible();
  await expect.element(sessions.getByText("grace · Acme · opened 2 hours ago")).toBeVisible();
  expect(href("p99 regression", sessions)).toBe("/app/profiler/sessions/1");

  // A live debug session resumes; an ended one leads to its machine.
  const debug = region("Debug sessions");
  await expect.element(debug.getByText("Live", { exact: true })).toBeVisible();
  expect(href("Resume api-1 pid 4242", debug)).toBe("/app/debug/s/11");
  expect(href("worker-2", debug)).toBe("/app/machines/5");
  await expect.element(debug.getByText("pid 77 · checkout · ended 2 hours ago")).toBeVisible();

  const recent = page.getByRole("list", { name: "Recently visited" });
  expect(href("deployment.environment = prod", recent)).toBe(profilerAt({ org: 7, filter: prod }));
  expect(href("Fleet overview", recent)).toBe("/app/profiler/dashboards/fleet-overview?org=7");
  expect(href("services", recent)).toBe("/app/projects/2");
  await expect.element(recent.getByText("Project · Personal · 1 day ago")).toBeVisible();

  await expectAccessible();
});

test("a new account's Home says what is missing and where to start", async () => {
  serve(EMPTY);
  render(() => <App history={memoryHistory("/app")} />);

  const fleet = region("Fleet");
  await expect
    .element(fleet.getByText("No machines are reporting yet", { exact: false }), LOADS)
    .toBeVisible();
  expect(href("Add a machine", fleet)).toBe("/app/machines/add");
  await expect
    .element(region("Profiling sessions").getByText("No saved sessions yet", { exact: false }))
    .toBeVisible();
  expect(href("Explore the live fleet", region("Profiling sessions"))).toBe("/app/profiler/live");
  await expect
    .element(region("Debug sessions").getByText("You have not debugged anything", { exact: false }))
    .toBeVisible();
  await expect
    .element(region("Recently visited").getByText("show up here", { exact: false }))
    .toBeVisible();
  await expectAccessible();
});

test("one org's fleet failing leaves the rest of Home working", async () => {
  serve({
    ...EMPTY,
    "/api/orgs": [{ id: 7, name: "Acme", base_permission: "write", role: "owner" }],
    "/api/fleet?org=7": Response.json({ error: "boom" }, { status: 500 }),
    "/api/fleet": overview(1, [{ environment: "dev", live: 2 }]),
    "/api/sessions?org=7": { orgId: 7, sessions: [], storage: STORAGE },
  });
  render(() => <App history={memoryHistory("/app")} />);

  const fleet = region("Fleet");
  await expect.element(fleet.getByText("Could not load Acme's fleet"), LOADS).toBeVisible();
  await expect.element(fleet.getByRole("region", { name: "Personal fleet" })).toBeVisible();
  await expect
    .element(fleet.getByText("No machines are reporting yet", { exact: false }))
    .not.toBeInTheDocument();
  await expect
    .element(region("Debug sessions").getByText("You have not debugged anything", { exact: false }))
    .toBeVisible();
});

test("the shell records the pages someone stays on, not the ones they pass through", async () => {
  const posted = serve(EMPTY);
  const visits = () => posted.filter((each) => each.path === "/api/users/me/visits");
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  try {
    const history = memoryHistory("/app/machines/5");
    render(() => <App history={history} />);

    // Passing through a machine on the way to a project records only the project.
    await vi.advanceTimersByTimeAsync(VISIT_DWELL_MS / 2);
    history.set({ value: "/app/projects/3/settings" });
    await vi.advanceTimersByTimeAsync(VISIT_DWELL_MS);
    await expect
      .poll(() => visits().map((each) => each.body))
      .toStrictEqual([{ kind: "project", id: 3 }]);

    // Another page of the same project is the same visit, and Home is none.
    history.set({ value: "/app/projects/3/collection" });
    await vi.advanceTimersByTimeAsync(VISIT_DWELL_MS);
    history.set({ value: "/app" });
    await vi.advanceTimersByTimeAsync(VISIT_DWELL_MS);
    expect(visits()).toHaveLength(1);
  } finally {
    vi.useRealTimers();
  }
});
