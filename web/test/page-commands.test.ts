import { createRoot, createSignal, flush } from "solid-js";
import { expect, test, vi } from "vitest";

import { destinations } from "../src/shell/destinations";
import { pageCommands, usePageCommands } from "../src/shell/pageCommands";
import { commandIndex } from "../src/ui/commands";

// @ts-expect-error -- Node's server build skips effects; exercise browser lifetimes.
vi.mock("solid-js", async () => await import("../node_modules/solid-js/dist/solid.js"));

test("page controls react to permission changes and unmount independently", () => {
  const [owner, setOwner] = createSignal(true);
  const mount = (id: string, visible: () => boolean) =>
    createRoot((dispose) => {
      usePageCommands(() => (visible() ? [{ id, group: "Page", title: id, run: vi.fn() }] : []));
      return dispose;
    });
  const first = mount("invite", owner);
  const second = mount("settings", () => true);
  const ids = () => {
    flush();
    return pageCommands()
      .map(({ id }) => id)
      .toSorted();
  };
  expect(ids()).toEqual(["invite", "settings"]);
  setOwner(false);
  expect(ids()).toEqual(["settings"]);
  setOwner(true);
  expect(ids()).toEqual(["invite", "settings"]);
  first();
  expect(ids()).toEqual(["settings"]);
  second();
  expect(ids()).toEqual([]);
});

test("supplemental navigation gates Admin and opens scoped templates and actions", () => {
  const navigate = vi.fn();
  const commands = destinations(navigate, false);
  expect(commands.some(({ title }) => title === "Admin")).toBe(false);
  commandIndex(destinations(navigate, true))("invite codes")[0]?.command.run();
  expect(navigate).toHaveBeenCalledWith("/app/admin");
  vi.stubGlobal("location", { search: "?owner=42" });
  try {
    for (const [query, href] of [
      ["install agent", "/app/machines/add?owner=42"],
      ["blank dashboard", "/app/dashboards/blank?org=42"],
      ["preset latency", "/app/dashboards/service-health?org=42"],
      ["template diff", "/app/dashboards/profile-comparison?org=42"],
    ] as const) {
      commandIndex(commands)(query)[0]?.command.run();
      expect(navigate).toHaveBeenLastCalledWith(href);
    }
  } finally {
    vi.unstubAllGlobals();
  }
});
