import type { RouteDefinition } from "@solidjs/router";
import { expect, test } from "vitest";

import { AUDIT_PAGES, type AuditMode, REDIRECTS } from "../e2e/audit-pages";
import { AUTH_PAGES, createProducts } from "../src/product";
import { PRODUCTS } from "../src/products";

const products = createProducts(PRODUCTS);

/** A concrete path a route pattern matches, to ask the product table where it shows. */
const sample = (route: string) =>
  route
    .replaceAll(/\/:[a-z]+\?/gu, "")
    .replaceAll(/:[a-z]+/gu, "1")
    .replace(/\*[a-z]+$/u, "x");

const join = (base: string, path: string) => (path === "/" ? base : `${base}${path}`);

async function tableOf(routes: (typeof PRODUCTS)[number]["routes"]) {
  return typeof routes === "function" ? (await routes()).routes : routes;
}

/** Every route the app serves, with the modes it shows a page in rather than Not found. */
async function servedRoutes(): Promise<{ route: string; mode: AuditMode }[]> {
  const served: { route: string; mode: AuditMode }[] = [
    { route: "/", mode: "local" },
    { route: "/", mode: "cloud" },
    { route: "*rest", mode: "local" },
    { route: "*rest", mode: "cloud" },
    ...AUTH_PAGES.map((route) => ({ route, mode: "cloud" as const })),
  ];
  for (const product of PRODUCTS) {
    const table: readonly RouteDefinition[] = await tableOf(product.routes);
    for (const each of table) {
      expect(typeof each.path, `${product.id} has a route without a string path`).toBe("string");
      const route = join(product.base, String(each.path));
      for (const mode of ["local", "cloud"] as const) {
        if (products.area(sample(route), mode).id === product.id) {
          served.push({ route, mode });
        }
      }
    }
  }
  return served;
}

const key = (entry: { route: string; mode: AuditMode }) => `${entry.mode} ${entry.route}`;

test("the viewport audit opens every page the route tables serve, in every mode", async () => {
  const served = (await servedRoutes()).map((each) => key(each)).toSorted();
  const covered = [...AUDIT_PAGES, ...REDIRECTS].map((each) => key(each));
  expect(served.filter((each) => !covered.includes(each))).toEqual([]);
  expect(covered.filter((each) => !served.includes(each))).toEqual([]);
});

test("each audited path is the page its entry names", () => {
  for (const page of AUDIT_PAGES) {
    const path = page.path.split("?")[0] ?? "";
    const area = products.area(path.replaceAll(/\{[a-z]+\}/gu, "1"), page.mode).id;
    const expected =
      page.route === "*rest" ? "missing" : products.area(sample(page.route), page.mode).id;
    expect(area, page.path).toBe(expected);
  }
});
