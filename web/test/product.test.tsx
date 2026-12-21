import { memoryHistory, type MemoryHistoryAdapter } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { flush, lazy } from "solid-js";
import { afterEach, describe, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { App } from "../src/App";
import { TimeSeries } from "../src/charts/TimeSeriesChart";
import { createDock, definePanes, DockView } from "../src/dock/Dock";
import { group, split } from "../src/dock/layout";
import { dashboardAt } from "../src/links";
import type { Product } from "../src/product";
import { PRODUCTS } from "../src/products";
import { WorkspaceMenus } from "../src/shell/WorkspaceMenus";
import { Page } from "../src/ui/PageFrame";
import { expectAccessible, render } from "./render";

// A stand-in for Metrics: its own routes, nav entry, menus, and panes, plugged in from here
// alone. Nothing in the shell or another product knows it exists.
let pings = 0;

const SPIKE = { service: "checkout" };

function MockHome() {
  return (
    <Page title="Mock metrics">
      <a href="/app/mock/ws">Open the mock workspace</a>
    </Page>
  );
}

function MockWorkspace() {
  const dock = createDock({
    panes: MOCK_PANES,
    context: () => ({ times: [0, 60_000, 120_000], values: [1, 9, 2] }),
    presets: [
      { id: "both", label: "Both", layout: split("row", [group(["spikes"]), group(["drill"])]) },
    ],
  });
  return (
    <>
      <WorkspaceMenus
        menus={[
          {
            label: "Mock",
            items: [{ kind: "item", id: "ping", label: "Ping the mock", run: () => (pings += 1) }],
          },
          { label: "View", items: dock.viewItems() },
        ]}
      />
      <DockView dock={dock} label="Mock panes" />
    </>
  );
}

function Broken(): JSX.Element {
  throw new Error("mock render bug");
}

// As when the server goes away before the page's code arrives.
const Unloadable = lazy(() =>
  Promise.reject(new TypeError("Failed to fetch dynamically imported module: /assets/x.js")),
);

const mock: Product = {
  id: "mock",
  label: "Mock",
  base: "/app/mock",
  nav: { in: "everywhere", icon: "Live" },
  cloudOnly: /^\/app\/mock\/fleet(\/|$)/u,
  workspaces: [/^\/app\/mock\/ws$/u],
  routes: () =>
    Promise.resolve({
      routes: [
        { path: "/", component: MockHome },
        { path: "/ws", component: MockWorkspace },
        { path: "/fleet", component: () => <Page title="Mock fleet" /> },
        { path: "/broken", component: Broken },
        { path: "/unloadable", component: Unloadable },
      ],
    }),
};

const MOCK_PANES = definePanes<{ times: number[]; values: number[] }>({ product: mock }, [
  {
    id: "spikes",
    title: "Spikes",
    render: (data) => (
      <TimeSeries
        label="Requests"
        series={[{ id: "rps", label: "Requests", xs: data.times, ys: data.values }]}
      />
    ),
  },
  {
    id: "drill",
    title: "Drill down",
    render: () => <a href={dashboardAt(SPIKE)}>Profile this spike</a>,
  },
]);

function mount(path: string): MemoryHistoryAdapter {
  // Local mode: microscope web answers /api/local, and nothing else is asked at start.
  vi.spyOn(window, "fetch").mockImplementation((input) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    return Promise.resolve(
      url.endsWith("/api/local")
        ? Response.json({ mode: "local", version: "0.1.0" })
        : new Response("not here", { status: 404 }),
    );
  });
  const history = memoryHistory(path);
  render(() => <App history={history} products={[...PRODUCTS, mock]} />);
  return history;
}

const shell = () => document.querySelector<HTMLElement>("[data-area]");
const navLabels = () =>
  page
    .getByRole("navigation", { name: "Main" })
    .getByRole("link")
    .elements()
    .map((each) => each.textContent);

const go = async (history: MemoryHistoryAdapter, path: string) => {
  history.set({ value: path });
  await expect.poll(() => history.get()).toBe(path);
  flush();
};

afterEach(() => {
  vi.restoreAllMocks();
  pings = 0;
});

describe("a product module", () => {
  test("the local dashboard library opens starters without hosted routes", async () => {
    const history = mount("/app/dashboards");
    const starters = page.getByRole("region", { name: "Start a dashboard" });
    await expect.element(starters).toBeVisible();
    expect(shell()?.dataset.layout).toBe("page");
    expect(
      starters
        .getByRole("link")
        .elements()
        .map((link) => link.getAttribute("href")),
    ).toEqual(
      ["service-health", "profile-comparison", "blank"].map(
        (id) => `/app/dashboards/local?starter=${id}`,
      ),
    );
    await go(history, "/app/dashboards/live");
    await expect.element(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
  });

  test("adds its pages and a sidebar entry without touching the shell", async () => {
    await page.viewport(1440, 900);
    const history = mount("/app/mock");
    await expect.element(page.getByRole("heading", { name: "Mock metrics" })).toBeVisible();
    expect(navLabels()).toEqual(["Debugger", "Dashboards", "Visualizers", "Mock"]);
    const link = page.getByRole("navigation", { name: "Main" }).getByRole("link", {
      name: "Mock",
    });
    await expect.element(link).toHaveAttribute("aria-current", "page");
    expect(shell()?.dataset.area).toBe("mock");
    expect(shell()?.dataset.layout).toBe("page");
    await expectAccessible();

    // A page under the base that the product does not have, and a cloud-only page offline.
    await go(history, "/app/mock/nope");
    await expect.element(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
    await go(history, "/app/mock/fleet");
    await expect.element(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
    expect(shell()?.dataset.area).toBe("missing");
  });

  test("its workspace gets menus, Ctrl+K commands, and only its own panes", async () => {
    await page.viewport(1440, 900);
    mount("/app/mock");
    await userEvent.click(page.getByRole("link", { name: "Open the mock workspace" }));
    await expect.element(page.getByRole("tab", { name: "Spikes" })).toBeVisible();
    expect(shell()?.dataset.layout).toBe("workspace");
    expect(document.querySelector("[data-pane='spikes'] canvas")).not.toBeNull();
    await expect
      .element(page.getByRole("link", { name: "Profile this spike" }))
      .toHaveAttribute("href", dashboardAt(SPIKE));

    const menus = page.getByRole("group", { name: "Workspace menus" });
    await userEvent.click(menus.getByRole("button", { name: "Mock" }));
    await userEvent.click(page.getByRole("menuitem", { name: "Ping the mock" }));
    expect(pings).toBe(1);

    await userEvent.click(menus.getByRole("button", { name: "View" }));
    const shown = page
      .getByRole("menuitem")
      .elements()
      .map((each) => each.textContent)
      .filter((each) => each?.startsWith("Show "));
    expect(shown).toEqual(["Show Spikes", "Show Drill down"]);
    await userEvent.keyboard("{Escape}");

    await userEvent.keyboard("{Control>}k{/Control}");
    const palette = page.getByRole("dialog");
    await expect
      .element(palette.getByRole("option", { name: /^Ping the mock\s*Mock$/u }))
      .toBeVisible();
    await expect.element(palette.getByRole("option", { name: /^Mock\s*Go to$/u })).toBeVisible();
    await userEvent.click(palette.getByRole("option", { name: /^Ping the mock\s*Mock$/u }));
    expect(pings).toBe(2);
    await expectAccessible();
  });

  test("a page that throws says it broke and logs why; one that cannot load blames the connection", async () => {
    await page.viewport(1440, 900);
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    const history = mount("/app/mock/broken");
    await expect.element(page.getByText("This page stopped working")).toBeVisible();
    expect(logged.mock.calls.flat()).toContainEqual(new Error("mock render bug"));

    logged.mockClear();
    await go(history, "/app/mock/unloadable");
    await expect.element(page.getByText("This page did not load")).toBeVisible();
    await expect.element(page.getByText(/^Check the connection/u)).toBeVisible();
    expect(logged).not.toHaveBeenCalled();
    await expectAccessible();
  });

  test("on a phone the sheet lists it and its workspace keeps its menus", async () => {
    await page.viewport(390, 844);
    const history = mount("/app/mock");
    await go(history, "/app/mock/ws");
    await expect.element(page.getByRole("tab", { name: "Spikes" })).toBeInTheDocument();
    await userEvent.click(page.getByRole("button", { name: "Open navigation" }));
    const sheet = page.getByRole("dialog", { name: "Navigation" });
    await expect
      .element(sheet.getByRole("link", { name: "Mock" }))
      .toHaveAttribute("aria-current", "true");
    await userEvent.keyboard("{Escape}");
    const menus = page.getByRole("group", { name: "Workspace menus" });
    await userEvent.click(menus.getByRole("button", { name: "Mock" }));
    await userEvent.click(page.getByRole("menuitem", { name: "Ping the mock" }));
    expect(pings).toBe(1);
  });
});
