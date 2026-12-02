import { afterEach, describe, expect, test, vi } from "vitest";

import {
  ago,
  defaultKeyName,
  enrollCommand,
  everyPage,
  type Look,
  ownerChoices,
  parseTags,
} from "../src/machines/api";
import type { Org } from "../src/orgs/api";

describe("parseTags", () => {
  test("reads pairs split by commas, trimming around each part", () => {
    expect(parseTags(" team=payments ,cluster = eu1,, ")).toEqual({
      tags: { team: "payments", cluster: "eu1" },
    });
    expect(parseTags("")).toEqual({ tags: {} });
    // A value may hold an equals sign; only the first one splits.
    expect(parseTags("query=a=b")).toEqual({ tags: { query: "a=b" } });
  });

  test("refuses what services would, before a key is made", () => {
    for (const bad of ["team", "=payments", "team=", "team = "]) {
      expect(parseTags(bad), bad).toHaveProperty("error");
    }
    expect(parseTags("environment=prod")).toEqual({
      error: "Pick the environment above instead of as a tag.",
    });
  });
});

test("the enroll command quotes the URL for the shell", () => {
  expect(enrollCommand("https://mse_abc@microscope.example")).toBe(
    "MICROSCOPE_ENROLL='https://mse_abc@microscope.example' microscope agent run",
  );
});

test("ago rounds down to the largest unit", () => {
  const now = 1_000_000_000_000;
  expect(ago(now / 1000, now)).toBe("just now");
  expect(ago(now / 1000 - 30, now)).toBe("30 seconds ago");
  expect(ago(now / 1000 - 61, now)).toBe("1 minute ago");
  expect(ago(now / 1000 - 7_300, now)).toBe("2 hours ago");
  expect(ago(now / 1000 - 3 * 86_400, now)).toBe("3 days ago");
  // A clock a little ahead of services' never says "in the future".
  expect(ago(now / 1000 + 10, now)).toBe("just now");
});

describe("everyPage", () => {
  const look: Look = {
    org: null,
    q: "",
    state: "any",
    capability: null,
    environment: null,
    tags: "",
    key: null,
    after: null,
    limit: 1,
  };
  const machine = (id: number) => ({
    id,
    hostname: `host-${id}`,
    state: "live",
    primary_ip: null,
    tags: {},
    agent_version: "1.0.0",
    created_at: 0,
    last_seen_at: 0,
    key: null,
    capabilities: null,
    region: null,
    node: null,
    warnings: [],
  });

  /** Answers one machine a page, with a cursor while more remain, and counts the asks. */
  function fleet(size: number, onPage: () => void = () => {}) {
    const asked: string[] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url = new URL(String(input), "http://test");
      asked.push(url.searchParams.get("after") ?? "");
      onPage();
      const at = Number(url.searchParams.get("after") ?? "0");
      const body = { machines: [machine(at)], next: at + 1 < size ? String(at + 1) : null };
      return Promise.resolve(new Response(JSON.stringify(body)));
    });
    return asked;
  }

  afterEach(() => {
    vi.restoreAllMocks();
  });

  test("follows the cursor up to the most it may show", async () => {
    const asked = fleet(10);
    const all = await everyPage(look, 3, new AbortController().signal);
    expect(all.machines.map((each) => each.id)).toEqual([0, 1, 2]);
    expect(all.more).toBe(true);
    expect(asked).toEqual(["", "1", "2"]);
  });

  test("stops asking once nobody wants the answer", async () => {
    const abort = new AbortController();
    const asked = fleet(10, () => abort.abort());
    await everyPage(look, 100, abort.signal);
    expect(asked).toEqual([""]);
  });
});

describe("ownerChoices", () => {
  const orgs: Org[] = [
    { id: 7, name: "Acme", base_permission: "read", role: "owner" },
    { id: 8, name: "Beta", base_permission: "read", role: "member" },
  ];

  test("lists Personal, then the orgs, leaving out ones the person cannot make keys in", () => {
    expect(ownerChoices(orgs, null, false).map((each) => each.label)).toEqual([
      "Personal",
      "Acme",
      "Beta",
    ]);
    expect(ownerChoices(orgs, null, true).map((each) => each.label)).toEqual(["Personal", "Acme"]);
    expect(ownerChoices(orgs, 8, true).map((each) => each.label)).toEqual([
      "Personal",
      "Acme",
      "Beta",
    ]);
  });

  test("keeps an org that is not in the list, so Personal is still a change", () => {
    expect(ownerChoices(orgs, 999, false)).toEqual([
      { value: 0, label: "Personal" },
      { value: 7, label: "Acme" },
      { value: 8, label: "Beta" },
      { value: 999, label: "Organization 999" },
    ]);
    expect(ownerChoices(null, 7, false)).toEqual([
      { value: 0, label: "Personal" },
      { value: 7, label: "Organization 7" },
    ]);
  });
});

test("default key names made in the same second still differ", () => {
  const now = new Date("2026-12-02T10:11:12.345Z");
  const first = defaultKeyName("prod", now, new Uint8Array([0x0a, 0xbc]));
  expect(first).toBe("prod 2026-12-02 10:11:12 0abc");
  expect(defaultKeyName("prod", now, new Uint8Array([0x0a, 0xbd]))).not.toBe(first);
});
