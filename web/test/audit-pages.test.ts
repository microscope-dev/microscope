import type { RouteDefinition } from "@solidjs/router";
import { beforeAll, expect, test } from "vitest";

import { AUDIT_PAGES, type AuditMode, REDIRECTS } from "../e2e/audit-pages";
import { createProducts } from "../src/product";
import { PRODUCTS } from "../src/products";
import { appRoutes } from "../src/routes";

const products = createProducts(PRODUCTS);
const MODES = ["local", "cloud"] as const;

const join = (base: string, path: string) =>
  base === "" ? path : path === "/" || path === "" ? base : `${base}${path}`;

/** Every leaf route the app's table declares, nested and lazy tables included, in order. */
async function leaves(
  defs: RouteDefinition | readonly RouteDefinition[],
  base = "",
): Promise<string[]> {
  const list = Array.isArray(defs) ? defs : [defs];
  const groups = await Promise.all(
    list.map(async (def) => {
      expect(typeof def.path, `a route under ${base || "/"} has no string path`).toBe("string");
      const route = join(base, String(def.path));
      let children: unknown = def.children;
      if (typeof children === "function") {
        children = ((await (children as () => Promise<unknown>)()) as { routes: unknown }).routes;
      }
      if (Array.isArray(children) ? children.length > 0 : children) {
        return leaves(children as RouteDefinition[], route);
      }
      return [route];
    }),
  );
  return groups.flat();
}

/** A route's patterns as the router expands them: each optional segment there or not. */
function patterns(route: string): string[] {
  const at = route.split("/").findIndex((segment) => segment.endsWith("?"));
  if (at < 0) {
    return [route.startsWith("*") ? `/${route}` : route];
  }
  const segments = route.split("/");
  const without = segments.filter((_, index) => index !== at).join("/");
  const withIt = segments.map((each, index) => (index === at ? each.slice(0, -1) : each));
  return [...patterns(withIt.join("/")), ...patterns(without)];
}

/** @solidjs/router's match and score (utils.ts createMatcher, scoreRoute), for leaf routes. */
function matches(pattern: string, path: string): boolean {
  const [head = "", splat] = pattern.split("/*", 2);
  const want = head.split("/").filter(Boolean);
  const have = path.split("/").filter(Boolean);
  if (have.length < want.length || (have.length > want.length && splat === undefined)) {
    return false;
  }
  return want.every((segment, at) =>
    segment.startsWith(":") ? true : segment.toLowerCase() === have[at]?.toLowerCase(),
  );
}

function score(pattern: string): number {
  const [head = "", splat] = pattern.split("/*", 2);
  const segments = head.split("/").filter(Boolean);
  return segments.reduce(
    (sum, segment) => sum + (segment.startsWith(":") ? 2 : 3),
    segments.length - (splat === undefined ? 0 : 1),
  );
}

/** The declared route the router picks for a path: highest score, then table order. */
function routeFor(routes: readonly string[], path: string): string | undefined {
  let best: { route: string; rank: number } | undefined;
  for (const [index, route] of routes.entries()) {
    for (const pattern of patterns(route)) {
      const rank = score(pattern) * 10_000 - index;
      if (matches(pattern, path) && (!best || rank > best.rank)) {
        best = { route, rank };
      }
    }
  }
  return best?.route;
}

/** A concrete path for a route, such as /app/machines/1 for /app/machines/:id. */
const sample = (route: string) =>
  patterns(route)[0]
    ?.replaceAll(/:[a-z]+/gu, "1")
    .replace(/\/\*[a-z]+$/u, "/x")
    .replace(/^$/u, "/") ?? route;

const key = (entry: { route: string; mode: AuditMode }) => `${entry.mode} ${entry.route}`;

let routes: string[] = [];

// Resolve all lazy product route tables once before tests run so cold Vite transforms under
// heavy parallel worker load are not charged against the first test's 5s budget.
beforeAll(async () => {
  routes = await leaves(appRoutes(products));
}, 30_000);

test("the viewport audit opens every page the route table serves, in every mode", () => {
  const served = routes
    .flatMap((route) =>
      MODES.filter((mode) => !products.hides(sample(route), mode)).map((mode) =>
        key({ route, mode }),
      ),
    )
    .toSorted();
  const covered = [...AUDIT_PAGES, ...REDIRECTS].map((each) => key(each));
  expect(served.filter((each) => !covered.includes(each))).toEqual([]);
  expect(covered.filter((each) => !served.includes(each))).toEqual([]);
});

test("each audited path opens the route its entry names", () => {
  for (const page of AUDIT_PAGES) {
    const path = (page.path.split("?")[0] ?? "").replaceAll(/\{[a-z]+\}/gu, "1");
    expect(routeFor(routes, path), page.path).toBe(page.route);
    expect(products.hides(path, page.mode), page.path).toBe(false);
  }
});

test("the router stand-in picks routes as @solidjs/router does", () => {
  expect(routeFor(routes, "/app/machines/keys")).toBe("/app/machines/keys");
  expect(routeFor(routes, "/app/machines/7")).toBe("/app/machines/:id");
  expect(routeFor(routes, "/app/orgs/7")).toBe("/app/orgs/:id");
  expect(routeFor(routes, "/app/orgs")).toBe("/app/orgs");
  expect(routeFor(routes, "/app/orgs/7/teams")).toBe("/app/orgs/:id/teams");
  expect(routeFor(routes, "/app/orgs/7/data/privacy")).toBe("/app/orgs/:id/data/:tab");
  expect(routeFor(routes, "/app/dashboards/local")).toBe("/app/dashboards/local");
  expect(routeFor(routes, "/app/dashboards/live")).toBe("/app/dashboards/live");
  expect(routeFor(routes, "/app/dashboards/service-health")).toBe("/app/dashboards/:id");
  expect(routeFor(routes, "/app/nowhere/at/all")).toBe("*rest");
  expect(routeFor(routes, "/")).toBe("/");
});
