import {
  machinePage,
  profilerAt,
  profilerCapture,
  profilerDashboard,
  profilerSession,
  projectPage,
} from "../links";
import { filters } from "../url";
import type { Visited } from "./api";

export const KIND_LABEL: Record<Visited["kind"], string> = {
  session: "Session",
  dashboard: "Dashboard",
  capture: "Capture",
  machine: "Machine",
  project: "Project",
  live: "Live fleet",
};

const FILTERS = filters();

/** Where a visit goes, from the parts services sent back. */
export function visitHref(visit: Visited): string {
  const org = visit.personal ? null : visit.org;
  switch (visit.kind) {
    case "session":
      return profilerSession(Number(visit.id));
    case "dashboard":
      return profilerDashboard(visit.id, org);
    case "capture":
      return profilerCapture(Number(visit.id));
    case "machine":
      return machinePage(Number(visit.id));
    case "project":
      return projectPage(Number(visit.id));
    case "live":
      return profilerAt({ org: org ?? 0, filter: FILTERS.parse(visit.filter ?? "") ?? [] });
  }
}

/** A live fleet visit has no name of its own, so it is named by its filters. */
export function visitName(visit: Visited): string {
  if (visit.kind !== "live") {
    return visit.name;
  }
  const filter = FILTERS.parse(visit.filter ?? "") ?? [];
  return filter.length === 0
    ? "Whole fleet"
    : filter.map((each) => `${each.key} = ${each.value}`).join(", ");
}
