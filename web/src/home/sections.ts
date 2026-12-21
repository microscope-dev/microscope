import { decode, encode, int, isUnder } from "../url";

export const sections = {
  Recent: "/app",
  Dashboards: "/app/dashboards",
  Visualizers: "/app/visualizers",
  Investigations: "/app/dashboards/sessions",
  Captures: "/app/dashboards/captures",
  Machines: "/app/machines",
  Projects: "/app/projects",
} as const;
export type Section = keyof typeof sections;
export const sectionNames = Object.keys(sections) as Section[];

const LIVE = "/app/dashboards/live";

// A page is under the longest of these it starts with. A recording opened from disk has no
// list of its own, so it counts as a capture.
const owned: readonly (readonly [string, Section | "Live"])[] = [
  [LIVE, "Live"] as const,
  ["/app/dashboards/local", "Captures"] as const,
  ...sectionNames
    .filter((name) => name !== "Recent")
    .map((name) => [sections[name], name] as const),
].toSorted(([a], [b]) => b.length - a.length);

/** The section a page belongs to, and whether it is the section's own list. */
export function sectionAt(pathname: string): { name: Section | "Live"; exact: boolean } | null {
  const path = pathname.replace(/\/+$/u, "");
  if (path === sections.Recent) {
    return { name: "Recent", exact: true };
  }
  const name = owned.find(([base]) => isUnder(path, base))?.[1];
  return name ? { name, exact: path === (name === "Live" ? LIVE : sections[name]) } : null;
}

// Personal is 0 throughout the UI. An unqualified list spans all memberships.
export const ALL = -1;
// Only for resources services has authorized, never for IDs supplied in a URL.
// Personal has a real database ID but is deliberately absent from the team list.
export const resourceOwner = (org: number, teams: readonly { id: number }[]) =>
  teams.some((team) => team.id === org) ? org : 0;

export const ownerFilter = { owner: int(ALL) };
export const sectionHref = (section: Section, owner: number) =>
  sections[section] + encode(ownerFilter, { owner });

/** Whose things a page shows, from its query. Lists say `owner` and dashboards say `org`. */
export function ownerIn(search: string): number {
  const { owner, org } = decode({ ...ownerFilter, org: int(0) }, search);
  return owner === ALL && org > 0 ? org : owner;
}
