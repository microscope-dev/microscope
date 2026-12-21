import { createSignal } from "solid-js";
import { afterEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import type { Scope } from "../src/dashboards/sql";
import { ScopeFilters } from "../src/fleet/ScopeFilters";
import type { Project } from "../src/orgs/api";
import { render } from "./render";

const projects: Project[] = [
  { id: 1, name: "Web", org: null, permission: "read", is_unassigned: false },
  {
    id: 2,
    name: "Analytics",
    org: { id: 7, name: "Team" },
    permission: "read",
    is_unassigned: false,
  },
];
const button = (name: string | RegExp) => page.getByRole("button", { name });

afterEach(() => {
  vi.unstubAllGlobals();
});

test("discovers scoped values and resets dependent filters when changing project", async () => {
  const requests: string[] = [];
  vi.stubGlobal("fetch", (path: string, init: RequestInit) => {
    expect(path).toBe("/api/query/dimensions");
    requests.push(String(init.body));
    return Response.json({
      orgId: 7,
      locked: false,
      projects: [],
      versions: {},
      adhoc: {},
      indexed: { "service.name": ["scheduler"], "deployment.environment": ["prod"] },
      machines: [{ id: 42, hostname: "server", environment: "prod", tags: {} }],
    });
  });
  const [scope, change] = createSignal<Scope>({ org: 7, seconds: 900 });
  render(() => (
    <ScopeFilters scope={scope()} owner={7} projects={projects} fixed={false} change={change} />
  ));
  await button(/^Service/u).click();
  await button("scheduler").click();
  await button(/^Environment/u).click();
  await button("prod").click();
  await button("Filter by machine").click();
  await page.getByRole("textbox").fill("SERV");
  await button("server #42").click();
  expect(scope()).toMatchObject({ machine: 42, service: "scheduler", environment: "prod" });
  await button(/^Project/u).click();
  expect(button("Web").elements()).toHaveLength(0);
  await page.getByRole("textbox").fill("ana");
  await userEvent.keyboard("{Enter}");
  expect(scope()).toEqual({ org: 7, seconds: 900, project: 2 });
  expect(requests).toHaveLength(2);
  expect(JSON.parse(requests[1] ?? "")).toMatchObject({
    scope: { org_id: 7, project_ids: [2], time_range: { duration_secs: 900 } },
  });
});

test("personal fixed project keeps typed filters available without discovery", async () => {
  let body = "";
  vi.stubGlobal("fetch", (_: string, init: RequestInit) => {
    body = String(init.body);
    return new Response(null, { status: 503 });
  });
  const [scope, change] = createSignal<Scope>({ org: 0, project: 1 });
  render(() => (
    <ScopeFilters scope={scope()} owner={0} projects={projects} fixed change={change} />
  ));
  await expect.element(button(/Project.*Web/u)).toBeDisabled();
  expect(body).not.toContain("org_id");
  await button(/^Service/u).click();
  await page.getByRole("textbox").fill(" worker ");
  await userEvent.keyboard("{Enter}");
  await button(/^Environment/u).click();
  await page.getByRole("textbox").fill("staging");
  await button("Use “staging”").click();
  expect(scope()).toEqual({ org: 0, project: 1, service: "worker", environment: "staging" });
  await button(/^Service/u).click();
  await page.getByRole("dialog").getByRole("button", { name: "All" }).click();
  expect(scope()).toEqual({ org: 0, project: 1, environment: "staging" });
});
