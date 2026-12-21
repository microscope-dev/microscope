import { encode, int } from "../url";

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

// Personal is 0 throughout the UI. An unqualified list spans all memberships.
export const ALL = -1;
// Only for resources services has authorized, never for IDs supplied in a URL.
// Personal has a real database ID but is deliberately absent from the team list.
export const resourceOwner = (org: number, teams: readonly { id: number }[]) =>
  teams.some((team) => team.id === org) ? org : 0;

export const ownerFilter = { owner: int(ALL) };
export const sectionHref = (section: Section, owner: number) =>
  sections[section] + encode(ownerFilter, { owner });
