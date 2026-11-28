import { afterEach, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import "../src/styles.css";
import { account, type User } from "../src/account";
import { directory } from "../src/orgs";
import { AppRouter, createMemoryHistory } from "../src/router";
import { SessionContext } from "../src/store";
import { fakeServer } from "./fake-server";
import { cleanup, render } from "./render";

const ME: User = { id: 1, username: "dev", email: "dev@microscope.dev", totp_enabled: false };

const jsonResponse = (body: unknown) =>
  Promise.resolve(
    new Response(JSON.stringify(body), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    }),
  );

function stubApi() {
  const real = globalThis.fetch;
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (!url.startsWith("/api/")) {
        return real(input);
      }
      if (url.startsWith("/api/users/me")) {
        return jsonResponse(ME);
      }
      if (url.startsWith("/api/orgs")) {
        return jsonResponse([{ id: 7, name: "Acme Corp", base_permission: "read", role: "owner" }]);
      }
      if (url.startsWith("/api/projects")) {
        return jsonResponse([]);
      }
      if (url.startsWith("/api/fleet")) {
        return jsonResponse({
          role: "owner",
          computed_at: Math.floor(Date.now() / 1000),
          total: { live: 3, quiet: 0, stopped: 0, revoked: 0 },
          groups: [],
          tags: [],
        });
      }
      if (url.startsWith("/api/dashboards")) {
        return jsonResponse({
          dashboards: [
            {
              id: "fleet-overview",
              name: "Fleet overview",
              description: "All environments, last hour.",
              builtin: true,
              updatedAt: null,
            },
          ],
        });
      }
      if (url.startsWith("/api/sessions")) {
        return jsonResponse({
          orgId: 7,
          sessions: [],
          storage: { pinnedBytes: 0, pinCapBytes: 50_000_000_000 },
        });
      }
      if (url.startsWith("/api/data/services")) {
        return jsonResponse({ services: [], rules: [], unassigned: [], projects: [] });
      }
      return jsonResponse({});
    }),
  );
  account.setState({ now: { kind: "in", user: ME }, notice: null });
}

afterEach(() => {
  cleanup();
  localStorage.clear();
  vi.unstubAllGlobals();
  account.setState({ now: { kind: "checking" }, notice: null, reset: null });
  directory.setState(
    { user: null, orgs: null, projects: null, invitations: null, error: null },
    true,
  );
});

it("redirects / to /app, collapses and expands the left rail, and navigates all four areas", async () => {
  stubApi();
  const server = await fakeServer();
  const history = createMemoryHistory("/");

  render(() => (
    <SessionContext value={server.session}>
      <AppRouter history={history} />
    </SessionContext>
  ));

  await expect.element(page.getByTestId("home-page")).toBeVisible();
  expect(history.location.pathname).toBe("/app");

  // Left rail starts expanded and collapses/expands with one click.
  const rail = page.getByTestId("app-rail");
  await expect.element(rail).toHaveAttribute("data-collapsed", "false");
  await userEvent.click(page.getByTestId("rail-toggle"));
  await expect.element(rail).toHaveAttribute("data-collapsed", "true");
  expect(localStorage.getItem("microscope-rail-collapsed")).toBe("true");
  await userEvent.click(page.getByTestId("rail-toggle"));
  await expect.element(rail).toHaveAttribute("data-collapsed", "false");

  // Navigate to Profiler Hub (/app/profiler)
  await userEvent.click(page.getByTestId("nav-profiler"));
  await expect.element(page.getByTestId("profiler-hub")).toBeVisible();
  expect(history.location.pathname).toBe("/app/profiler");

  // Navigate to Machines (/app/machines)
  await userEvent.click(page.getByTestId("nav-machines"));
  await expect.element(page.getByTestId("machines-page")).toBeVisible();
  expect(history.location.pathname).toBe("/app/machines");

  // Navigate to Debugger Start (/app/debug/start)
  await userEvent.click(page.getByTestId("nav-debugger"));
  await expect.element(page.getByTestId("debug-start-page")).toBeVisible();
  expect(history.location.pathname).toBe("/app/debug/start");

  // Navigate to Organizations & Data Policy (/app/orgs/7/data/services)
  await userEvent.click(page.getByTestId("nav-orgs"));
  await expect.element(page.getByTestId("account-shell")).toBeVisible();
  await userEvent.click(page.getByRole("link", { name: /Acme Corp/u }));
  await expect.element(page.getByTestId("org-view")).toBeVisible();
  await userEvent.click(page.getByRole("button", { name: "Data Policy" }));
  await expect.element(page.getByTestId("data-policy-panel")).toBeVisible();
  expect(history.location.pathname).toBe("/app/orgs/7/data/services");
});
