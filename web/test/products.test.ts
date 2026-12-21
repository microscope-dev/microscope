import { describe, expect, test } from "vitest";

import { machinePage, dashboardAt, capturePage, sessionPage } from "../src/links";
import { createProducts, type Mode, type Product } from "../src/product";
import { PRODUCTS } from "../src/products";

const mock: Product = {
  id: "mock",
  label: "Mock",
  base: "/app/mock",
  nav: { in: "everywhere", icon: "Live" },
  cloudOnly: /^\/app\/mock\/fleet(\/|$)/u,
  workspaces: [/^\/app\/mock\/ws\/[^/]+$/u],
  routes: () => Promise.resolve({ routes: [] }),
};

const PATHS = [
  "/app",
  "/app/debug/s/local",
  "/app/dashboards/live",
  "/app/dashboards/local",
  "/app/machines/7",
  "/app/login",
  "/app/dashboards/service-health",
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
    expect(labels("cloud")).toEqual(["Mock"]);
    expect(labels("local")).toEqual(["Debugger", "Dashboards", "Visualizers", "Mock"]);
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
    ["a taken id", { id: "dashboards", base: "/app/mock" }],
    ["a malformed id", { id: "Mock" }],
    ["the sign-in pages' id", { id: "auth" }],
    ["the not-found id", { id: "missing" }],
    ["another product's base", { base: "/app/debug" }],
    ["a base inside another product", { base: "/app/dashboards/mock" }],
    ["a base around another product", { id: "app", base: "/app" }],
    ["a sign-in page", { base: "/app/login" }],
    ["a base outside /app", { base: "/mock" }],
    ["a trailing slash", { base: "/app/mock/" }],
    ["a cloud-only product in the local nav", { cloudOnly: true }],
    ["a local-only product in the cloud nav", { localOnly: true }],
    ["a product that is both cloud-only and local-only", { cloudOnly: true, localOnly: true }],
  ])("refuses %s", (_, change) => {
    expect(() => createProducts([...PRODUCTS, { ...mock, ...change }])).toThrow();
  });
});

describe("cross-product links", () => {
  const products = createProducts(PRODUCTS);

  test("a live dashboard carries IDs and escaped service and environment names", () => {
    const scope = {
      org: 4,
      project: 12,
      machine: 31,
      service: "checkout api",
      environment: "test&dev",
    };
    expect(dashboardAt(scope)).toBe(
      "/app/dashboards/live?environment=test%26dev&machine=31&org=4&project=12&service=checkout+api",
    );
    expect(dashboardAt()).toBe("/app/dashboards/live");
  });

  test.each([
    [dashboardAt({ org: 2 }), "dashboards"],
    [sessionPage(7), "dashboards"],
    [capturePage(9), "dashboards"],
    [machinePage(3), "machines"],
  ])("%s opens a %s page", (href, product) => {
    const path = new URL(href, "https://microscope.dev").pathname;
    expect(products.area(path, "cloud").id).toBe(product);
    expect(products.isWorkspace(path)).toBe(false);
  });
});
