/** The products and page groups under /app. Each owns a URL prefix and its own layouts. */
export type Area =
  | "home"
  | "debugger"
  | "profiler"
  | "machines"
  | "orgs"
  | "account"
  | "auth"
  | "metrics"
  | "logs"
  | "traces"
  | "missing";

export interface AreaInfo {
  label: string;
  /** Where the top bar's product link goes. */
  href: string;
  /** Shown in the product nav. */
  nav: boolean;
  /** Needs services; hidden and unreachable under `microscope web`. */
  cloudOnly: boolean;
}

export const AREAS: Record<Area, AreaInfo> = {
  home: { label: "Home", href: "/app", nav: true, cloudOnly: false },
  debugger: { label: "Debugger", href: "/app/debug", nav: true, cloudOnly: false },
  profiler: { label: "Profiler", href: "/app/profiler", nav: true, cloudOnly: false },
  machines: { label: "Machines", href: "/app/machines", nav: true, cloudOnly: true },
  orgs: { label: "Organizations", href: "/app/orgs", nav: false, cloudOnly: true },
  account: { label: "Account", href: "/app/account", nav: false, cloudOnly: true },
  auth: { label: "Sign in", href: "/app/login", nav: false, cloudOnly: true },
  metrics: { label: "Metrics", href: "/app/metrics", nav: false, cloudOnly: true },
  logs: { label: "Logs", href: "/app/logs", nav: false, cloudOnly: true },
  traces: { label: "Traces", href: "/app/traces", nav: false, cloudOnly: true },
  missing: { label: "Not found", href: "/app", nav: false, cloudOnly: false },
};

export const NAV_AREAS = (Object.keys(AREAS) as Area[]).filter((area) => AREAS[area].nav);

const PREFIXES: readonly [string, Area][] = [
  ["/app/debug", "debugger"],
  ["/app/profiler", "profiler"],
  ["/app/machines", "machines"],
  ["/app/orgs", "orgs"],
  ["/app/account", "account"],
  ["/app/metrics", "metrics"],
  ["/app/logs", "logs"],
  ["/app/traces", "traces"],
];

const AUTH_PAGES = new Set([
  "login",
  "signup",
  "confirm-email",
  "login-link",
  "reset-password",
  "signed-in",
  "sso",
  "cli-login",
  "join",
]);

/** Which area a path belongs to. Prefixes match whole segments, so /app/debugger is missing. */
export function areaOf(pathname: string): Area {
  const path = pathname.replace(/\/+$/u, "");
  if (path === "/app") {
    return "home";
  }
  for (const [prefix, area] of PREFIXES) {
    if (path === prefix || path.startsWith(`${prefix}/`)) {
      return area;
    }
  }
  const rest = path.startsWith("/app/") ? path.slice("/app/".length) : "";
  return AUTH_PAGES.has(rest) ? "auth" : "missing";
}

/** Fleet profiling needs services; only /app/profiler/local works offline. */
const FLEET = /^\/app\/profiler\/(dashboards|sessions|captures|live)(\/|$)/u;

/** The area a path shows in a mode. Under `microscope web`, cloud-only pages do not exist. */
export function areaIn(pathname: string, mode: "local" | "cloud"): Area {
  const area = areaOf(pathname);
  const cloudOnly = AREAS[area].cloudOnly || FLEET.test(pathname);
  return mode === "local" && cloudOnly ? "missing" : area;
}

const WORKSPACES = [
  /^\/app\/debug\/s\/[^/]+$/u,
  /^\/app\/profiler\/(dashboards|sessions|captures)\/[^/]+$/u,
  /^\/app\/profiler\/(local|live)$/u,
];

/** Workspaces are rearrangeable multi-pane sessions; everything else is a normal App Page. */
export function isWorkspace(pathname: string): boolean {
  const path = pathname.replace(/\/+$/u, "");
  return WORKSPACES.some((pattern) => pattern.test(path));
}
