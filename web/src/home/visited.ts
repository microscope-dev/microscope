import {
  machinePage,
  dashboardAt,
  dashboardFilters,
  capturePage,
  dashboardPage,
  sessionPage,
  projectPage,
} from "../links";
import { decode } from "../url";
import type { Visited } from "./api";

export const KIND_LABEL: Record<Visited["kind"], string> = {
  session: "Session",
  dashboard: "Dashboard",
  capture: "Capture",
  machine: "Machine",
  project: "Project",
  live: "Live fleet",
};

/** Where a visit goes, from the parts services sent back. */
export function visitHref(visit: Visited): string {
  const org = visit.personal ? null : visit.org;
  switch (visit.kind) {
    case "session":
      return sessionPage(Number(visit.id));
    case "dashboard":
      return dashboardPage(visit.id, org);
    case "capture":
      return capturePage(Number(visit.id));
    case "machine":
      return machinePage(Number(visit.id));
    case "project":
      return projectPage(Number(visit.id));
    case "live":
      return dashboardAt({ org: org ?? 0, ...decode(dashboardFilters, visit.filter ?? "") });
  }
}

/** A live fleet visit has no name of its own, so it is named by its filters. */
export function visitName(visit: Visited): string {
  if (visit.kind !== "live") {
    return visit.name;
  }
  const filter = Object.entries(decode(dashboardFilters, visit.filter ?? ""));
  return (
    filter
      .filter(([, value]) => value)
      .map(([key, value]) => `${key} = ${value}`)
      .join(", ") || "Whole fleet"
  );
}
