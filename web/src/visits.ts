/**
 * Pages worth coming back to, which Home lists under Recently visited. Each product says which
 * of its pages are visits (`Product.visit`); the shell records them and services keeps the
 * newest per person. Services resolves names and drops what the person can no longer see.
 */
import { sendJson } from "./api";
import { dashboardFilters } from "./links";
import { decode, encode, int } from "./url";

/** One visited page, as services stores it. A null org is the person's own. */
export type Visit =
  | { kind: "session" | "capture" | "machine" | "project"; id: number }
  | { kind: "dashboard"; id: string; org: number | null }
  | { kind: "live"; org: number | null; filter: string };

const ID = /^\d{1,15}$/u;

/** A numeric id from a path segment, or null for anything else. */
export const idIn = (segment: string | undefined): number | null =>
  segment !== undefined && ID.test(segment) ? Number(segment) : null;

const WHERE = { org: int(0) };

/** The org a cloud page names with ?org=, where 0 or none is the person's own. */
export const orgIn = (search: string): number | null => {
  const org = decode(WHERE, search).org;
  return org === 0 ? null : org;
};

/** The live fleet at an org and filter, ignoring the time range and anything else in the URL. */
export function liveVisit(search: string): Visit {
  return {
    kind: "live",
    org: orgIn(search),
    filter: encode(dashboardFilters, decode(dashboardFilters, search)).slice(1),
  };
}

/** What services wants for a visit: ids as JSON numbers or names, and no null org. */
function body(visit: Visit): Record<string, unknown> {
  if (visit.kind === "dashboard" || visit.kind === "live") {
    const { org, ...rest } = visit;
    return org === null ? rest : { ...rest, org };
  }
  return visit;
}

/** Records a visit. Losing one is harmless, so failures are dropped. */
export function recordVisit(visit: Visit): void {
  sendJson("POST", "/api/users/me/visits", body(visit)).catch(() => {});
}

/** The same visit, for skipping repeats as someone moves around one page. */
export const visitKey = (visit: Visit | null) => (visit === null ? "" : JSON.stringify(visit));
