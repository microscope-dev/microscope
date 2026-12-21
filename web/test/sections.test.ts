import { describe, expect, test } from "vitest";

import { ALL, ownerIn, sectionAt } from "../src/home/sections";
import { capturePage, dashboardAt, machinePage, projectPage, sessionPage } from "../src/links";

describe("sectionAt", () => {
  test.each([
    ["/app", "Recent", true],
    ["/app/", "Recent", true],
    ["/app/dashboards", "Dashboards", true],
    ["/app/dashboards/", "Dashboards", true],
    ["/app/dashboards/7", "Dashboards", false],
    ["/app/dashboards/service-health", "Dashboards", false],
    ["/app/dashboards/livery", "Dashboards", false],
    [dashboardAt(), "Live", true],
    ["/app/dashboards/sessions", "Investigations", true],
    [sessionPage(9), "Investigations", false],
    ["/app/dashboards/captures", "Captures", true],
    [capturePage(3), "Captures", false],
    ["/app/dashboards/local", "Captures", false],
    ["/app/visualizers/flame", "Visualizers", false],
    ["/app/machines", "Machines", true],
    ["/app/machines/add", "Machines", false],
    [machinePage(4), "Machines", false],
    [`${projectPage(2)}/symbols`, "Projects", false],
  ] as const)("%s is in %s", (path, name, exact) => {
    expect(sectionAt(path)).toEqual({ name, exact });
  });

  test.each(["/", "/app/account", "/app/orgs/3", "/app/admin", "/app/login", "/app/machinesx"])(
    "%s is in no section",
    (path) => {
      expect(sectionAt(path)).toBeNull();
    },
  );
});

test.each([
  ["", ALL],
  ["?q=web", ALL],
  ["?owner=0", 0],
  ["?owner=4", 4],
  ["?org=4", 4],
  ["?org=0", ALL],
  ["?owner=5&org=4", 5],
  ["?owner=0&org=4", 0],
  ["?org=nonsense", ALL],
])("%s shows things of owner %d", (search, owner) => {
  expect(ownerIn(search)).toBe(owner);
});
