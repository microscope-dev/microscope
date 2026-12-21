/**
 * Every page the viewport audit (audit.spec.ts) opens. test/audit-pages.test.ts checks this
 * against the route tables, so a new route fails that test until it is listed here.
 */

export type AuditMode = "local" | "cloud";

/** Who opens a cloud page. Local pages have no accounts. */
export type AuditAs = "owner" | "signed-out";

export interface AuditPage {
  /** The route as its table writes it, under its product's base, such as /app/machines/:id. */
  route: string;
  mode: AuditMode;
  /**
   * What to open. {org}, {machine}, {capture}, {dashboard}, {session}, and {code} are
   * filled from the data the audit sets up once per worker.
   */
  path: string;
  as?: AuditAs;
  /** Text that shows once the page has what it loads, for pages without a settled h1. */
  ready?: string;
  /** Shows what a real recording agent sent, so it opens in an org with one. */
  agent?: true;
}

/** Routes that only send you elsewhere, with where they land, which audit.spec.ts checks. */
export const REDIRECTS: readonly { route: string; mode: AuditMode; lands: string }[] = [
  { route: "/", mode: "local", lands: "/app/debug/start" },
  { route: "/", mode: "cloud", lands: "/app" },
  { route: "/app/projects/personal/settings", mode: "cloud", lands: "/app/account/workspace" },
  { route: "/app", mode: "local", lands: "/app/debug/start" },
  { route: "/app/debug", mode: "local", lands: "/app/debug/start" },
];

const DATA_TABS = ["collection", "privacy", "symbols", "storage"] as const;
const ORG_SECTIONS = ["teams", "projects", "sso", "settings"] as const;

export const AUDIT_PAGES: readonly AuditPage[] = [
  // Local: `microscope web` with a program stopped at a breakpoint, or with two captures.
  { route: "/app/debug/start", mode: "local", path: "/app/debug/start" },
  {
    route: "/app/debug/s/:session",
    mode: "local",
    path: "/app/debug/s/local",
    ready: "Stopped",
  },
  { route: "/app/dashboards", mode: "local", path: "/app/dashboards" },
  { route: "/app/visualizers", mode: "local", path: "/app/visualizers" },
  { route: "/app/visualizers/:id", mode: "local", path: "/app/visualizers/flame" },
  {
    route: "/app/dashboards/local",
    mode: "local",
    path: "/app/dashboards/local",
    ready: "frames",
  },
  { route: "*rest", mode: "local", path: "/app/nowhere" },

  // Cloud, signed in as an org owner with a machine, a capture, a dashboard, and a session.
  { route: "/app", mode: "cloud", path: "/app" },
  { route: "/app/visualizers", mode: "cloud", path: "/app/visualizers" },
  { route: "/app/visualizers/:id", mode: "cloud", path: "/app/visualizers/latency" },
  { route: "/app/dashboards", mode: "cloud", path: "/app/dashboards?owner={org}" },
  { route: "/app/dashboards/sessions", mode: "cloud", path: "/app/dashboards/sessions" },
  { route: "/app/dashboards/captures", mode: "cloud", path: "/app/dashboards/captures" },
  {
    route: "/app/dashboards/captures/:id",
    mode: "cloud",
    path: "/app/dashboards/captures/{capture}",
    ready: "frames",
  },
  {
    route: "/app/dashboards/live",
    mode: "cloud",
    path: "/app/dashboards/live?org={org}",
    ready: "frames",
    agent: true,
  },
  {
    route: "/app/dashboards/:id",
    mode: "cloud",
    path: "/app/dashboards/{dashboard}",
    ready: "frames",
    agent: true,
  },
  {
    route: "/app/dashboards/sessions/:id",
    mode: "cloud",
    path: "/app/dashboards/sessions/{session}",
    ready: "frames",
    agent: true,
  },
  { route: "/app/dashboards/local", mode: "cloud", path: "/app/dashboards/local" },
  { route: "/app/machines", mode: "cloud", path: "/app/machines?owner={org}", agent: true },
  { route: "/app/machines/add", mode: "cloud", path: "/app/machines/add?owner={org}" },
  { route: "/app/machines/keys", mode: "cloud", path: "/app/machines/keys?owner={org}" },
  { route: "/app/machines/:id", mode: "cloud", path: "/app/machines/{machine}", agent: true },
  { route: "/app/orgs", mode: "cloud", path: "/app/orgs" },
  { route: "/app/orgs/invitations", mode: "cloud", path: "/app/orgs/invitations" },
  { route: "/app/orgs/:id", mode: "cloud", path: "/app/orgs/{org}" },
  ...ORG_SECTIONS.map((section) => ({
    route: `/app/orgs/:id/${section}`,
    mode: "cloud" as const,
    path: `/app/orgs/{org}/${section}`,
  })),
  ...DATA_TABS.map((tab) => ({
    route: "/app/orgs/:id/data/:tab",
    mode: "cloud" as const,
    path: `/app/orgs/{org}/data/${tab}`,
  })),
  { route: "/app/account", mode: "cloud", path: "/app/account" },
  { route: "/app/account/security", mode: "cloud", path: "/app/account/security" },
  { route: "/app/account/workspace", mode: "cloud", path: "/app/account/workspace" },
  { route: "/app/projects", mode: "cloud", path: "/app/projects" },
  { route: "/app/projects/:id", mode: "cloud", path: "/app/projects/{project}" },
  {
    route: "/app/projects/:id/collection",
    mode: "cloud",
    path: "/app/projects/{project}/collection",
  },
  { route: "/app/projects/:id/symbols", mode: "cloud", path: "/app/projects/{project}/symbols" },
  { route: "/app/projects/:id/settings", mode: "cloud", path: "/app/projects/{project}/settings" },
  { route: "/app/admin", mode: "cloud", path: "/app/admin" },
  { route: "/app/cli-login", mode: "cloud", path: "/app/cli-login?code={code}" },
  { route: "*rest", mode: "cloud", path: "/app/nowhere" },

  // Cloud, signed out.
  { route: "/app/login", mode: "cloud", path: "/app/login", as: "signed-out" },
  { route: "/app/signup", mode: "cloud", path: "/app/signup", as: "signed-out" },
  { route: "/app/confirm-email", mode: "cloud", path: "/app/confirm-email", as: "signed-out" },
  { route: "/app/login-link", mode: "cloud", path: "/app/login-link", as: "signed-out" },
  { route: "/app/reset-password", mode: "cloud", path: "/app/reset-password", as: "signed-out" },
  { route: "/app/signed-in", mode: "cloud", path: "/app/signed-in", as: "signed-out" },
  { route: "/app/sso", mode: "cloud", path: "/app/sso", as: "signed-out" },
  { route: "/app/join", mode: "cloud", path: "/app/join", as: "signed-out" },
];
