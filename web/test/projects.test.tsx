import { memoryHistory } from "@solidjs/router";
import { afterEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { App } from "../src/App";
import { render } from "./render";

const LOADS = { timeout: 2500 };

const FEATURES = {
  email: false,
  totp: false,
  passkeys: false,
  agents: false,
  invite_only: false,
  sso: { google: false, github: false, saml: false },
};

afterEach(() => {
  vi.restoreAllMocks();
  localStorage.clear();
});

test("master-detail projects shows personal and org projects, creates via modal, guides setup, renames, and deletes", async () => {
  const projects: {
    id: number;
    name: string;
    org: { id: number; name: string } | null;
    permission: "admin";
    is_unassigned: boolean;
  }[] = [
    { id: 1, name: "services", org: null, permission: "admin", is_unassigned: false },
    {
      id: 2,
      name: "checkout",
      org: { id: 7, name: "Acme" },
      permission: "admin",
      is_unassigned: false,
    },
  ];
  const rules: {
    id: number;
    kind: string;
    pattern: string;
    action: string;
    projectId: number | null;
    projectName: string | null;
    serviceName: string | null;
  }[] = [];
  let nextProjectId = 3;
  let nextRuleId = 10;

  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    const json = (body: unknown, status = 200) => Promise.resolve(Response.json(body, { status }));
    if (url.endsWith("/api/local")) {
      return json({ mode: "cloud" });
    }
    if (url.endsWith("/api/features")) {
      return json(FEATURES);
    }
    if (url.endsWith("/api/users/me")) {
      return json({ username: "ada", email: "ada@example.com", email_confirmed: true });
    }
    if (url.endsWith("/api/users/me/preferences")) {
      return json({ theme: "system", density: "compact", profiler_units: "percent" });
    }
    if (url.endsWith("/api/orgs")) {
      return json([{ id: 7, name: "Acme", role: "owner" }]);
    }
    if (url.endsWith("/api/projects") && method === "GET") {
      return json(projects);
    }
    if (url.endsWith("/api/projects") && method === "POST") {
      const body = JSON.parse(String(init?.body ?? "{}")) as { name: string; org_id?: number };
      const org = body.org_id === 7 ? { id: 7, name: "Acme" } : null;
      const made = {
        id: nextProjectId++,
        name: body.name,
        org,
        permission: "admin" as const,
        is_unassigned: false,
      };
      projects.push(made);
      return json(made, 201);
    }
    const patchMatch = /\/api\/projects\/(\d+)$/u.exec(url);
    if (patchMatch && method === "PATCH") {
      const id = Number(patchMatch[1]);
      const body = JSON.parse(String(init?.body ?? "{}")) as { name: string };
      const found = projects.find((each) => each.id === id);
      if (found) {
        found.name = body.name;
        return json(found);
      }
      return json({ error: "not found" }, 404);
    }
    if (patchMatch && method === "DELETE") {
      const id = Number(patchMatch[1]);
      const idx = projects.findIndex((each) => each.id === id);
      if (idx >= 0) {
        projects.splice(idx, 1);
      }
      return Promise.resolve(new Response(null, { status: 204 }));
    }
    if (url.includes("/api/data/services")) {
      return json({
        isOwner: true,
        projects: projects.map((each) => ({
          id: each.id,
          name: each.name,
          isUnassigned: each.is_unassigned,
        })),
        services: [],
        rules,
        unassigned: [],
      });
    }
    if (url.endsWith("/api/data/rules") && method === "POST") {
      const body = JSON.parse(String(init?.body ?? "{}")) as {
        kind: string;
        pattern: string;
        action: string;
        projectId: number | null;
        serviceName: string | null;
      };
      const proj = projects.find((each) => each.id === body.projectId);
      const made = {
        id: nextRuleId++,
        kind: body.kind,
        pattern: body.pattern,
        action: body.action,
        projectId: body.projectId,
        projectName: proj?.name ?? null,
        serviceName: body.serviceName,
      };
      rules.push(made);
      return json(made, 201);
    }
    if (url.includes("/api/data/recording")) {
      return json({
        isOwner: true,
        policies: [],
        machines: [],
        bursts: [],
        totalEstimatedBytesPerDay: 0,
        limitWarnings: [],
      });
    }
    if (url.includes("/api/data/symbols")) {
      return json({
        isOwner: true,
        serverUrl: "https://example.test",
        projects: projects.map((each) => ({ id: each.id, name: each.name, canWrite: true })),
        builds: [],
        missingSummary: { missingBuildCount: 0, missingTimePercent: 0 },
        tokens: [],
      });
    }
    if (url.includes("/api/fleet/overview")) {
      return json({
        total: { live: 1, quiet: 0, stopped: 0, enrolled: 1 },
        environments: [],
        tags: [],
      });
    }
    if (url.includes("/api/captures")) {
      return json({ orgId: 0, captures: [] });
    }
    return json({ error: "not mocked" }, 404);
  });

  const history = memoryHistory("/app/projects");
  render(() => <App history={history} />);

  // /app/projects opens the first project ("services") directly, while listing BOTH personal and org projects in the sidebar.
  await expect
    .element(page.getByRole("heading", { name: "services", level: 1 }), LOADS)
    .toBeVisible();
  const sidebar = page.getByRole("navigation", { name: "Projects" });
  await expect.element(sidebar.getByRole("link", { name: "services" }), LOADS).toBeVisible();
  await expect.element(sidebar.getByRole("link", { name: "checkout" }), LOADS).toBeVisible();

  // Clicking an org project in the sidebar opens it in the center pane.
  await userEvent.click(sidebar.getByRole("link", { name: "checkout" }));
  await expect
    .element(page.getByRole("heading", { name: "checkout", level: 1 }), LOADS)
    .toBeVisible();
  await expect
    .element(page.getByRole("link", { name: "Open in Dashboards" }))
    .toHaveAttribute("href", "/app/dashboards/live?org=7&project=2");

  // Create a new project via the sidebar modal and land in its guided setup.
  await userEvent.click(page.getByRole("button", { name: "+ New project" }));
  const createDialog = page.getByRole("dialog", { name: "New project" });
  await userEvent.fill(createDialog.getByLabelText("Project name"), "payments");
  await userEvent.click(createDialog.getByRole("button", { name: "Create project" }));
  await expect
    .element(page.getByRole("heading", { name: "payments", level: 1 }), LOADS)
    .toBeVisible();
  await expect.element(page.getByText("1. Connect a machine"), LOADS).toBeVisible();

  // Add a routing rule directly from the onboarding checklist.
  await userEvent.fill(page.getByLabelText("Pattern"), "pay-*");
  await userEvent.click(page.getByRole("button", { name: "Route into payments" }));
  await expect.element(page.getByText("1 rule"), LOADS).toBeVisible();

  // Rename and delete the project from Settings.
  await userEvent.click(page.getByRole("link", { name: "Settings" }));
  const nameInput = page.getByRole("region", { name: "General" }).getByLabelText("Project name");
  await userEvent.clear(nameInput);
  await userEvent.fill(nameInput, "billing");
  await userEvent.click(page.getByRole("button", { name: "Save" }));
  await expect
    .element(page.getByRole("heading", { name: "billing", level: 1 }), LOADS)
    .toBeVisible();

  await userEvent.click(page.getByRole("button", { name: "Delete project" }));
  const deleteDialog = page.getByRole("dialog", { name: "Delete project?" });
  await userEvent.click(deleteDialog.getByRole("button", { name: "Delete" }));
  await expect
    .element(page.getByRole("heading", { name: "services", level: 1 }), LOADS)
    .toBeVisible();
});
