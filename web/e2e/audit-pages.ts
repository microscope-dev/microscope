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
   * What to open. {org}, {machine}, {capture}, {dashboard}, {session}, {remote}, and {code} are
   * filled from the data the audit sets up once per worker.
   */
  path: string;
  as?: AuditAs;
  /** Text that shows once the page has what it loads, for pages without a settled h1. */
  ready?: string;
  /** Shows what a real recording agent sent, so it opens in an org with one. */
  agent?: true;
  /** A live remote debug session, {remote}, on a machine of its own. */
  remote?: true;
}

/** Routes that only send you elsewhere, with where they land, which audit.spec.ts checks. */
export const REDIRECTS: readonly { route: string; mode: AuditMode; lands: string }[] = [
  { route: "/", mode: "local", lands: "/app/debug/start" },
  { route: "/", mode: "cloud", lands: "/app" },
  { route: "/app", mode: "local", lands: "/app/debug/start" },
  { route: "/app/debug", mode: "local", lands: "/app/debug/start" },
  { route: "/app/debug", mode: "cloud", lands: "/app/debug/start" },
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
  { route: "/app/profiler", mode: "local", path: "/app/profiler" },
  {
    route: "/app/profiler/local",
    mode: "local",
    path: "/app/profiler/local",
    ready: "840 samples",
  },
  { route: "*rest", mode: "local", path: "/app/nowhere" },

  // Cloud, signed in as an org owner with a machine, a capture, a dashboard, and a session.
  { route: "/app", mode: "cloud", path: "/app" },
  { route: "/app/debug/start", mode: "cloud", path: "/app/debug/start" },
  {
    route: "/app/debug/s/:session",
    mode: "cloud",
    path: "/app/debug/s/{remote}",
    ready: "Stopped",
    remote: true,
  },
  {
    route: "/app/debug/s/:session",
    mode: "cloud",
    path: "/app/debug/s/999999",
    ready: "No such debug session.",
  },
  { route: "/app/profiler", mode: "cloud", path: "/app/profiler?org={org}" },
  {
    route: "/app/profiler/captures/:id",
    mode: "cloud",
    path: "/app/profiler/captures/{capture}",
    ready: "840 samples",
  },
  {
    route: "/app/profiler/live",
    mode: "cloud",
    path: "/app/profiler/live?org={org}&range=15m",
    ready: "hot_function",
    agent: true,
  },
  {
    route: "/app/profiler/dashboards/:id",
    mode: "cloud",
    path: "/app/profiler/dashboards/{dashboard}",
    ready: "hot_function",
    agent: true,
  },
  {
    route: "/app/profiler/sessions/:id",
    mode: "cloud",
    path: "/app/profiler/sessions/{session}",
    ready: "hot_function",
    agent: true,
  },
  { route: "/app/profiler/local", mode: "cloud", path: "/app/profiler/local" },
  { route: "/app/machines", mode: "cloud", path: "/app/machines?org={org}", agent: true },
  { route: "/app/machines/add", mode: "cloud", path: "/app/machines/add?org={org}" },
  { route: "/app/machines/keys", mode: "cloud", path: "/app/machines/keys?org={org}" },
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
  { route: "/app/account/sessions", mode: "cloud", path: "/app/account/sessions" },
  { route: "/app/projects", mode: "cloud", path: "/app/projects" },
  {
    route: "/app/projects/personal/settings",
    mode: "cloud",
    path: "/app/projects/personal/settings",
  },
  { route: "/app/projects/:id", mode: "cloud", path: "/app/projects/{project}" },
  {
    route: "/app/projects/:id/collection",
    mode: "cloud",
    path: "/app/projects/{project}/collection",
  },
  { route: "/app/projects/:id/symbols", mode: "cloud", path: "/app/projects/{project}/symbols" },
  { route: "/app/projects/:id/settings", mode: "cloud", path: "/app/projects/{project}/settings" },
  { route: "/app/admin", mode: "cloud", path: "/app/admin" },
  { route: "/app/metrics/*rest", mode: "cloud", path: "/app/metrics" },
  { route: "/app/logs/*rest", mode: "cloud", path: "/app/logs" },
  { route: "/app/traces/*rest", mode: "cloud", path: "/app/traces" },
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
