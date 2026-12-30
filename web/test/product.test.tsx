import type { JSX } from "@solidjs/web";
import { afterEach, describe, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { createDock, definePanes, DockView } from "../src/dock/Dock";
import { group, split } from "../src/dock/layout";
import { dashboardAt } from "../src/links";
import type { Product } from "../src/product";
import { PRODUCTS } from "../src/products";
import { WorkspaceMenus } from "../src/shell/WorkspaceMenus";
import { Page } from "../src/ui/PageFrame";
import { mountApp, navigateTo } from "./cloud-api";
import { expectAccessible } from "./render";

// A stand-in product: its own routes, nav entry, menus, and panes, plugged in without
// touching the shell or another product.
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
      ],
    }),
};

const MOCK_PANES = definePanes<{ times: number[]; values: number[] }>({ product: mock }, [
  {
    id: "spikes",
    title: "Spikes",
    render: (data) => <canvas aria-label="Requests" data-points={data.values.length} />,
  },
  {
    id: "drill",
    title: "Drill down",
    render: () => <a href={dashboardAt(SPIKE)}>Profile this spike</a>,
  },
]);

const mount = (path: string) =>
  mountApp(path, { mode: "local", me: null, products: [...PRODUCTS, mock] }).history;

const shell = () => document.querySelector<HTMLElement>("[data-area]");
const navLabels = () =>
  page
    .getByRole("navigation", { name: "Main" })
    .getByRole("link")
    .elements()
    .map((each) => each.textContent);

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
    await navigateTo(history, "/app/dashboards/live");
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
    await navigateTo(history, "/app/mock/nope");
    await expect.element(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
    await navigateTo(history, "/app/mock/fleet");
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

  test("a page that throws says it broke and logs why", async () => {
    await page.viewport(1440, 900);
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    mount("/app/mock/broken");
    await expect.element(page.getByText("This page stopped working")).toBeVisible();
    expect(logged.mock.calls.flat()).toContainEqual(new Error("mock render bug"));
    await expectAccessible();
  });
});
