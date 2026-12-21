import { encode, int } from "../url";

export const sections = {
  Recent: "/app",
  Dashboards: "/app/dashboards",
  Investigations: "/app/dashboards/sessions",
  Captures: "/app/dashboards/captures",
  Machines: "/app/machines",
} as const;
export type Section = keyof typeof sections;
export const sectionNames = Object.keys(sections) as Section[];

// Personal is 0 throughout the UI. An unqualified list spans all memberships.
export const ALL = -1;
export const ownerFilter = { owner: int(ALL) };
export const sectionHref = (section: Section, owner: number) =>
  sections[section] + encode(ownerFilter, { owner });
