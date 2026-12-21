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

export const visitTypes = {
  session: { label: "Investigation", icon: "Investigations" },
  dashboard: { label: "Dashboard", icon: "Dashboards" },
  capture: { label: "Capture", icon: "Captures" },
  machine: { label: "Machine", icon: "Machines" },
  project: { label: "Project", icon: "Projects" },
  live: { label: "Live fleet", icon: "Live" },
} as const;

/** Where a visit goes, from the parts services sent back. */
export function visitHref(
  visit: Pick<Visited, "kind" | "id" | "org" | "personal" | "filter">,
): string {
  const org = visit.personal ? null : visit.org;
  switch (visit.kind) {
    case "session":
      return sessionPage(Number(visit.id));
    case "dashboard":
      return dashboardPage(visit.id, org);
    case "capture":
      return capturePage(Number(visit.id), org);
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
