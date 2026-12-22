import { readFile } from "node:fs/promises";
import * as path from "node:path";

import { afterEach, expect, test, vi } from "vitest";

import type { Dashboard } from "../src/dashboards/model";
import health from "../src/dashboards/service-health.json";
import {
  createDashboard,
  createSession,
  fetchDashboard,
  fetchSession,
  sessionName,
  updateDashboard,
} from "../src/fleet/saved";

const file = health as Dashboard;
const scope = {
  org: 2,
  project: 3,
  service: "checkout",
  compare: { kind: "shift", offset_secs: 3600 },
} as const;

afterEach(() => vi.unstubAllGlobals());

test("the file travels alone and only the original revision authorizes a replacement", async () => {
  const wasm = await readFile(path.join(import.meta.dirname, "..", "generated", "microscope.wasm"));
  const url = "/api/dashboards/7";
  let saved = file;
  let revision = '"1"';
  vi.stubGlobal("fetch", (input: string, init?: RequestInit) => {
    if (!String(input).startsWith("/api/")) return Promise.resolve(new Response(wasm));
    const request = new URL(input, "https://example.com");
    const headers = new Headers(init?.headers);
    if (init?.method === "POST") {
      expect(request.searchParams.get("org")).toBe("2");
      expect(request.searchParams.get("project")).toBe("3");
      expect(JSON.parse(request.searchParams.get("scope") ?? "")).toMatchObject({
        project_ids: [3],
        time_range: { kind: "relative" },
        filters: [{ dimension: "service.name", value: "checkout" }],
      });
      expect(init.body).toBe(JSON.stringify(file));
      return new Response(null, { status: 201, headers: { Location: url, ETag: revision } });
    }
    if (request.pathname === "/api/dashboards") {
      return Response.json({
        orgId: 2,
        dashboards: [
          {
            id: "7",
            builtin: false,
            orgId: 2,
            projectId: 3,
            name: saved.title,
            description: "",
            ownerUsername: "me",
            canEdit: true,
            locked: false,
            scope: {},
            updatedAt: 1,
          },
        ],
        recentSessions: [],
        storage: { pinnedBytes: 0, pinCapBytes: 1, detailDays: 7, sessionDays: 7 },
      });
    }
    expect(request.pathname).toBe(url);
    if (init?.method === "PATCH") {
      if (headers.get("If-Match") !== revision) return new Response(null, { status: 412 });
      saved = JSON.parse(String(init.body)) as Dashboard;
      revision = '"2"';
    }
    return Response.json(saved, { headers: { ETag: revision } });
  });
  const created = await createDashboard(scope, 3, file);
  const opened = await fetchDashboard(created.id, 2);
  expect(opened).toMatchObject({ definition: file, projectId: 3, revision: created.revision });
  const winner = { ...file, title: "Winner" };
  expect(await updateDashboard(opened.id, opened.revision, winner)).toBe('"2"');
  await expect(updateDashboard(opened.id, created.revision, file)).rejects.toMatchObject({
    status: 412,
  });
  expect((await fetchDashboard(opened.id, 2)).definition).toEqual(winner);
});

test("investigations freeze both windows and keep exact nanoseconds and an independent definition", async () => {
  const fromNs = "1764000000123456789";
  const toNs = "1764000060000600001";
  let snapshot = "";
  vi.stubGlobal("fetch", (_input: string, init?: RequestInit) => {
    if (init?.method === "POST") {
      const body = String(init.body);
      expect(body).toContain(`"start_time":${fromNs}`);
      expect(body).toContain(`"end_time":${toNs}`);
      expect(JSON.parse(body)).toMatchObject({
        source_dashboard_id: 7,
        scope: { time_range: { kind: "absolute" }, compare: { kind: "shift", offset_secs: 3600 } },
      });
      const metadata = {
        id: 4,
        orgId: 2,
        projectId: 3,
        captureId: null,
        ownerUsername: "me",
        isOwner: true,
        name: null,
        keptAt: null,
        pinStatus: "none",
        pinnedBytes: 0,
        expiresAt: 8,
        lastOpenedAt: 1,
        createdAt: 1,
        locked: false,
      };
      snapshot = `${JSON.stringify(metadata).slice(0, -1)},${body.slice(1)}`;
    }
    return new Response(snapshot);
  });
  const draft = structuredClone(file);
  const made = await createSession({ ...scope, fromNs, toNs }, draft, "7");
  draft.title = "After";
  const session = await fetchSession(made.id);
  expect(sessionName(session)).toBe("Investigation 4");
  expect(sessionName({ ...session, name: "Incident" })).toBe("Incident");
  expect(session.layout).toEqual(file);
  expect(session.scope.time_range).toMatchObject({ start_time: fromNs, end_time: toNs });
});

test.each([
  ["today", { today: true }, { kind: "relative", duration_secs: 86_400 }],
  ["less than a minute", { seconds: 30 }, { kind: "relative", duration_secs: 60 }],
  ["no time", {}, { kind: "relative", duration_secs: 3600 }],
  [
    "a paused range",
    { seconds: 60, pausedMs: 1_800_000_000_000 },
    { kind: "relative", duration_secs: 60 },
  ],
])("a dashboard saved while showing %s opens on a range services keeps", async (_, time, kept) => {
  let saved: unknown;
  vi.stubGlobal("fetch", (input: string) => {
    saved = JSON.parse(new URL(input, "https://example.com").searchParams.get("scope") ?? "");
    return Promise.resolve(
      new Response(null, { status: 201, headers: { Location: "/api/dashboards/7", ETag: '"1"' } }),
    );
  });
  await createDashboard({ org: 2, ...time }, null, file);
  expect(saved).toMatchObject({ time_range: kept });
});

test("an investigation of a paused range ends where it was paused", async () => {
  const pausedMs = 1_800_000_000_000;
  let body = "";
  vi.stubGlobal("fetch", (_input: string, init?: RequestInit) => {
    body = String(init?.body);
    return Promise.resolve(new Response("{}", { status: 400 }));
  });
  await expect(createSession({ org: 2, seconds: 60, pausedMs }, file)).rejects.toThrow();
  expect(body).toContain(`"start_time":${pausedMs - 60_000}000000`);
  expect(body).toContain(`"end_time":${pausedMs}000000`);
});
