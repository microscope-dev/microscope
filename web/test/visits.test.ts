import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import type { Visited } from "../src/home/api";
import { visitHref, visitName } from "../src/home/visited";
import {
  machinePage,
  dashboardAt,
  capturePage,
  dashboardPage,
  sessionPage,
  projectPage,
} from "../src/links";
import { createProducts } from "../src/product";
import { PRODUCTS } from "../src/products";
import type { Visit } from "../src/visits";

const products = createProducts(PRODUCTS);

/** The visit an in-app link counts as, the way the shell sees it. */
const visitAt = (href: string): Visit | null => {
  const url = new URL(href, "https://microscope.test");
  return products.visit(url.pathname, url.search);
};

describe("which pages are visits", () => {
  test.each<[string, Visit]>([
    [sessionPage(12), { kind: "session", id: 12 }],
    [capturePage(3), { kind: "capture", id: 3 }],
    [machinePage(40), { kind: "machine", id: 40 }],
    [projectPage(5), { kind: "project", id: 5 }],
    ["/app/projects/5/collection", { kind: "project", id: 5 }],
    ["/app/projects/5/settings/", { kind: "project", id: 5 }],
    [dashboardPage("9", 7), { kind: "dashboard", id: "9", org: null }],
    [dashboardPage("service-health", 7), { kind: "dashboard", id: "service-health", org: 7 }],
    [dashboardPage("service-health", null), { kind: "dashboard", id: "service-health", org: null }],
    [dashboardAt(), { kind: "live", org: null, filter: "" }],
    [
      `${dashboardAt({ org: 7, environment: "prod" })}&range=5m`,
      { kind: "live", org: 7, filter: "environment=prod" },
    ],
  ])("%s", (href, visit) => {
    expect(visitAt(href)).toStrictEqual(visit);
  });

  test.each([
    "/app",
    "/app/dashboards",
    "/app/dashboards/local",
    "/app/dashboards/sessions",
    "/app/dashboards/captures",
    "/app/dashboards/sessions/abc",
    "/app/dashboards/sessions/1/2",
    "/app/dashboards/captures/1e3",
    "/app/machines",
    "/app/machines/add",
    "/app/machines?owner=7&env=prod",
    "/app/projects",
    "/app/projects/personal/settings",
    "/app/projects/5/collection/extra",
    "/app/debug/s/4",
    "/app/debug/start",
    "/app/account",
    "/app/orgs/3",
    "/app/login",
  ])("%s is not", (href) => {
    expect(visitAt(href)).toBeNull();
  });
});

const ORG = 7;

const visited =
  (visit: Omit<Visited, "org" | "org_name" | "personal" | "visited_at">) =>
  (personal: boolean): Visited => ({
    ...visit,
    org: ORG,
    org_name: personal ? "Personal" : "Acme",
    personal,
    visited_at: 0,
  });

/** What services sends back for a recorded visit. */
function echo(visit: Visit, personal: boolean): Visited {
  const base = { name: "x", filter: null };
  switch (visit.kind) {
    case "dashboard":
      return visited({ ...base, kind: "dashboard", id: visit.id })(personal);
    case "live":
      return visited({ ...base, kind: "live", id: "", filter: visit.filter, name: "" })(personal);
    default:
      return visited({ ...base, kind: visit.kind, id: String(visit.id) })(personal);
  }
}

describe("Home's links back", () => {
  const id = fc.integer({ min: 1, max: 2 ** 40 });
  const part = fc.string({ minLength: 1, maxLength: 12 });
  const visit: fc.Arbitrary<Visit> = fc.oneof(
    fc.record({
      kind: fc.constantFrom(
        "session" as const,
        "capture" as const,
        "machine" as const,
        "project" as const,
      ),
      id,
    }),
    fc.record({
      kind: fc.constant("dashboard" as const),
      id: fc.oneof(id.map(String), fc.constantFrom("service-health", "profile-comparison")),
      org: fc.constant(ORG),
    }),
    fc.record({
      kind: fc.constant("live" as const),
      org: fc.constant(ORG),
      filter: fc
        .record(
          { environment: part, machine: id.map(String), project: id.map(String), service: part },
          { requiredKeys: [] },
        )
        .map((each) => new URLSearchParams(each).toString()),
    }),
  );

  test("open the page that was visited", () => {
    fc.assert(
      fc.property(visit, fc.boolean(), (each, personal) => {
        const back = visitAt(visitHref(echo(each, personal)));
        // A personal org is no org in a link, and a saved dashboard never names one.
        const org = personal ? null : ORG;
        const expected =
          each.kind === "live"
            ? { ...each, org }
            : each.kind === "dashboard"
              ? { ...each, org: /^\d+$/u.test(each.id) ? null : org }
              : each;
        // fast-check's records have no prototype, so compare by value.
        expect(back).toEqual(expected);
      }),
    );
  });

  test("reopen a team capture in its organization", () => {
    const capture = { kind: "capture", id: 3 } as const;
    expect(visitHref(echo(capture, false))).toBe("/app/dashboards/captures/3?owner=7");
    expect(visitHref(echo(capture, true))).toBe("/app/dashboards/captures/3");
  });

  test("name a live fleet by its filters", () => {
    const live = (filter: string) => echo({ kind: "live", org: ORG, filter }, false);
    expect(visitName(live(""))).toBe("Whole fleet");
    expect(visitName(live("environment=prod&service=api"))).toBe(
      "service = api, environment = prod",
    );
  });
});
