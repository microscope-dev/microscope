import type { Product } from "../product";
import { idIn, liveVisit, orgIn, type Visit } from "../visits";

const PAGE = /^\/app\/profiler\/(dashboards|sessions|captures)\/([^/]+)$/u;

function visit(path: string, search: string): Visit | null {
  if (path === "/app/profiler/live") {
    return liveVisit(search);
  }
  const [, what, raw = ""] = PAGE.exec(path) ?? [];
  if (what === "dashboards") {
    let id = raw;
    try {
      id = decodeURIComponent(raw);
    } catch {
      return null;
    }
    // A built-in dashboard is the same in every org, so its visit names the org.
    return { kind: "dashboard", id, org: idIn(id) === null ? orgIn(search) : null };
  }
  const id = idIn(raw);
  if (id === null) {
    return null;
  }
  return what === "sessions"
    ? { kind: "session", id }
    : what === "captures"
      ? { kind: "capture", id }
      : null;
}

export const profilerProduct: Product = {
  id: "profiler",
  label: "Profiler",
  base: "/app/profiler",
  nav: "everywhere",
  // Fleet profiling needs services; the hub and /app/profiler/local work offline.
  cloudOnly: /^\/app\/profiler\/(dashboards|sessions|captures|live)(\/|$)/u,
  workspaces: [
    /^\/app\/profiler\/(dashboards|sessions|captures)\/[^/]+$/u,
    /^\/app\/profiler\/(local|live)$/u,
  ],
  routes: () => import("./routes"),
  visit,
};
