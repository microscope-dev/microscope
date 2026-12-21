import { describe, expect, test } from "vitest";

import { createProducts } from "../src/product";
import { PRODUCTS } from "../src/products";
import { parseFeatures, parseLocal } from "../src/runtime";
import { parseSearch } from "../src/shell/search";
import { commandIndex, type Command } from "../src/ui/commands";

describe("areas", () => {
  const products = createProducts(PRODUCTS);

  test.each([
    ["/app", "home"],
    ["/app/", "home"],
    ["/app/debug", "missing"],
    ["/app/debug/start", "missing"],
    ["/app/debug/s/local", "missing"],
    ["/app/dashboards/sessions/9f2a", "dashboards"],
    ["/app/machines/add", "machines"],
    ["/app/orgs/3/data/privacy", "orgs"],
    ["/app/account/security", "account"],
    ["/app/login", "auth"],
    ["/app/cli-login", "auth"],
    ["/app/dashboards/service-health", "dashboards"],
    ["/app/debugger", "missing"],
    ["/app/machinesx", "missing"],
    ["/app/login/extra", "missing"],
    ["/", "missing"],
    ["/machines", "missing"],
  ] as const)("%s is in %s", (path, area) => {
    expect(products.area(path, "cloud").id).toBe(area);
  });

  test.each([
    ["/app/machines/7", "missing"],
    ["/app/login", "missing"],
    ["/app/account/security", "missing"],
    ["/app/dashboards/live", "missing"],
    ["/app/dashboards/sessions/9", "missing"],
    ["/app/dashboards/captures/3", "missing"],
    ["/app/dashboards/7", "missing"],
    ["/app/dashboards/service-health", "missing"],
    ["/app/dashboards/local", "dashboards"],
    ["/app/dashboards", "dashboards"],
    ["/app/debug/s/local", "debugger"],
    ["/app", "home"],
  ] as const)("local mode shows %s as %s", (path, area) => {
    expect(products.area(path, "local").id).toBe(area);
  });

  test("only debugger sessions are workspaces", () => {
    expect(products.isWorkspace("/app/debug/s/local")).toBe(true);
    expect(products.isWorkspace("/app/dashboards/7/")).toBe(false);
    expect(products.isWorkspace("/app/dashboards/local")).toBe(false);
    expect(products.isWorkspace("/app/debug/start")).toBe(false);
    expect(products.isWorkspace("/app/debug/s")).toBe(false);
    expect(products.isWorkspace("/app/debug/s/a/b")).toBe(false);
    expect(products.isWorkspace("/app/dashboards")).toBe(false);
    expect(products.isWorkspace("/app/machines/7")).toBe(false);
  });

  test("hides local-only pages in cloud mode and cloud-only pages in local mode", () => {
    expect(products.hides("/app/debug", "cloud")).toBe(true);
    expect(products.hides("/app/debug/start", "cloud")).toBe(true);
    expect(products.hides("/app/debug/s/local", "cloud")).toBe(true);
    expect(products.hides("/app/debug/start", "local")).toBe(false);
    expect(products.hides("/app/machines/7", "local")).toBe(true);
    expect(products.hides("/app/machines/7", "cloud")).toBe(false);
    expect(products.hides("/app/nowhere", "cloud")).toBe(false);
    expect(products.hides("/app/nowhere", "local")).toBe(false);
  });

  test("the cloud groups resource lists under Home and the local library stays independent", () => {
    const labels = (mode: "local" | "cloud") => products.nav(mode).map((each) => each.label);
    expect(labels("cloud")).toEqual(["Home"]);
    expect(labels("local")).toEqual(["Debugger", "Dashboards", "Visualizers"]);
  });
});

describe("command search", () => {
  const command = (title: string, group = "Go to", keywords?: string): Command => ({
    id: title,
    title,
    group,
    ...(keywords ? { keywords } : {}),
    run: () => {},
  });
  const all = [
    command("Machines"),
    command("Use dark theme", "Theme", "appearance color"),
    command("Debugger"),
    command("Step over", "Debug"),
    command("Organizations"),
  ];
  const match = commandIndex(all);
  const titles = (query: string) => match(query).map((each) => each.command.title);

  test("an exact name beats a prefix", () => {
    expect(commandIndex([command("CPU time"), command("CPU")])("cpu")[0]?.command.title).toBe(
      "CPU",
    );
  });

  test("filters compose without interpreting IPv6 addresses as filters", () => {
    expect(parseSearch("org:Kauri env:prod machine:web tag:team=payments ::1")).toEqual({
      org: "Kauri",
      env: "prod",
      kind: "machine",
      tag: "team=payments",
      q: "web ::1",
    });
    expect(parseSearch("type:investigation checkout")).toEqual({ kind: "session", q: "checkout" });
  });

  test("an empty query lists everything in order", () => {
    expect(titles("")).toEqual(all.map((each) => each.title));
  });

  test("ranks title prefixes over word starts over inner text", () => {
    expect(titles("de")).toEqual(["Debugger", "Step over", "Use dark theme"]);
  });

  test("needs every word to match", () => {
    expect(titles("dark color")).toEqual(["Use dark theme"]);
    expect(titles("dark machines")).toEqual([]);
  });

  test("matches letters in order as a last resort", () => {
    expect(titles("orgs")).toEqual(["Organizations"]);
    expect(titles("sgro")).toEqual([]);
  });
});

describe("runtime answers", () => {
  const features = {
    email: true,
    totp: false,
    passkeys: true,
    agents: false,
    inviteOnly: false,
    sso: { google: true, github: false, saml: true },
  };
  const wire = {
    email: true,
    totp: false,
    passkeys: true,
    agents: false,
    invite_only: false,
    sso: { google: true, github: false, saml: true },
  };

  test("reads what services says it offers", () => {
    expect(parseFeatures({ ...wire, extra: 1 })).toEqual(features);
    expect(parseFeatures({ ...wire, invite_only: true })).toEqual({
      ...features,
      inviteOnly: true,
    });
    const { invite_only: _, ...legacy } = wire;
    expect(parseFeatures(legacy)).toEqual(features);
  });

  test.each([
    null,
    [],
    { ...wire, email: "yes" },
    { ...wire, invite_only: "yes" },
    { ...wire, sso: null },
    { ...wire, sso: { google: true, github: false } },
  ])("refuses a malformed features answer: %j", (body) => {
    expect(() => parseFeatures(body)).toThrow(/unexpected shape/u);
  });

  test("reads the local server's answer", () => {
    expect(parseLocal({ mode: "local", version: "0.1.0" })).toEqual({
      version: "0.1.0",
      role: null,
      captures: [],
    });
    expect(parseLocal({ mode: "local", version: "0.1.0", role: "view" })).toEqual({
      version: "0.1.0",
      role: "view",
      captures: [],
    });
    expect(
      parseLocal({ mode: "local", version: "0.1.0", captures: ["a.usprof", "b.usprof"] }).captures,
    ).toEqual(["a.usprof", "b.usprof"]);
    expect(() => parseLocal({ mode: "local", version: "0.1.0", captures: [3] })).toThrow();
    expect(() => parseLocal({ mode: "cloud", version: "0.1.0" })).toThrow();
    expect(() => parseLocal({ mode: "local", version: "0.1.0", role: "admin" })).toThrow();
  });
});
