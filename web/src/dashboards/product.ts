import type { Product } from "../product";
import { idIn, liveVisit, orgIn, type Visit } from "../visits";

export const boardId = /^(?!(?:local|live|sessions|captures)$)(?:[a-z][a-z0-9-]*|\d{1,15})$/u;

function visit(path: string, search: string): Visit | null {
  if (path === "/app/dashboards/live") return liveVisit(search);
  const match = /^\/app\/dashboards\/(?:(sessions|captures)\/)?([^/]+)$/u.exec(path);
  if (!match) return null;
  const [, resource, raw = ""] = match;
  const id = idIn(raw);
  if (resource) {
    if (id === null) return null;
    return resource === "sessions" ? { kind: "session", id } : { kind: "capture", id };
  }
  return boardId.test(raw)
    ? { kind: "dashboard", id: raw, org: id === null ? orgIn(search) : null }
    : null;
}

export const dashboardsProduct: Product = {
  id: "dashboards",
  label: "Dashboards",
  base: "/app/dashboards",
  nav: { in: "local", icon: "Dashboards" },
  cloudOnly: /^\/app\/dashboards\/(?!local$)/u,
  routes: () => import("./routes"),
  visit,
};
