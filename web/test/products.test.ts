import { describe, expect, test } from "vitest";

import { createProducts, type Mode, type Product } from "../src/product";
import { PRODUCTS } from "../src/products";

const mock: Product = {
  id: "mock",
  label: "Mock",
  base: "/app/mock",
  nav: "everywhere",
  cloudOnly: /^\/app\/mock\/fleet(\/|$)/u,
  workspaces: [/^\/app\/mock\/ws\/[^/]+$/u],
  routes: () => Promise.resolve({ routes: [] }),
};

const PATHS = [
  "/app",
  "/app/debug/s/local",
  "/app/profiler/live",
  "/app/profiler/local",
  "/app/machines/7",
  "/app/login",
  "/app/metrics/cpu",
  "/app/mocks",
  "/app/nope",
];

describe("a new product module", () => {
  const before = createProducts(PRODUCTS);
  const after = createProducts([...PRODUCTS, mock]);

  test("owns its base and nothing else", () => {
    expect(after.area("/app/mock", "cloud").id).toBe("mock");
    expect(after.area("/app/mock/ws/1/", "cloud").id).toBe("mock");
    expect(after.area("/app/mocks", "cloud").id).toBe("missing");
    for (const mode of ["local", "cloud"] as const) {
      for (const path of PATHS) {
        expect(after.area(path, mode), `${path} in ${mode}`).toEqual(before.area(path, mode));
        expect(after.isWorkspace(path)).toBe(before.isWorkspace(path));
      }
    }
  });

  test("shows its nav entry after the others, and hides cloud-only pages offline", () => {
    const labels = (mode: Mode) => after.nav(mode).map((each) => each.label);
    expect(labels("cloud")).toEqual(["Home", "Debugger", "Profiler", "Machines", "Mock"]);
    expect(labels("local")).toEqual(["Debugger", "Profiler", "Mock"]);
    expect(after.area("/app/mock/fleet/3", "local").id).toBe("missing");
    expect(after.area("/app/mock/fleet/3", "cloud").id).toBe("mock");
    expect(after.area("/app/mock/fleets", "local").id).toBe("mock");
  });

  test("lays out its own workspaces as workspaces", () => {
    expect(after.isWorkspace("/app/mock/ws/1")).toBe(true);
    expect(after.isWorkspace("/app/mock/ws")).toBe(false);
    expect(after.isWorkspace("/app/mock")).toBe(false);
  });

  test.each([
    ["a taken id", { id: "profiler", base: "/app/mock" }],
    ["a malformed id", { id: "Mock" }],
    ["another product's base", { base: "/app/debug" }],
    ["a base inside another product", { base: "/app/profiler/mock" }],
    ["a base around another product", { id: "app", base: "/app" }],
    ["a sign-in page", { base: "/app/login" }],
    ["a base outside /app", { base: "/mock" }],
    ["a trailing slash", { base: "/app/mock/" }],
    ["a cloud-only product in the local nav", { cloudOnly: true }],
  ])("refuses %s", (_, change) => {
    expect(() => createProducts([...PRODUCTS, { ...mock, ...change }])).toThrow();
  });
});
