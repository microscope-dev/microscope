import { type At, stopPath } from "./focus";

export const APP = "/app";

export type AppArea = "home" | "debugger" | "profiler" | "machines" | "orgs" | "account" | "auth";

export function appPath(sub = ""): string {
  if (!sub || sub === "/") {
    return APP;
  }
  return sub.startsWith("/") ? `${APP}${sub}` : `${APP}/${sub}`;
}

export function debugPath(sub = ""): string {
  return sub ? appPath(`/debug/${sub.replace(/^\/+/u, "")}`) : appPath("/debug");
}

export function debugSessionPath(session: string): string {
  return appPath(`/debug/s/${session}`);
}

export function debugStopPath(session: string, at: At): string {
  return stopPath(session, at);
}

export function profilerPath(sub = ""): string {
  return sub ? appPath(`/profiler/${sub.replace(/^\/+/u, "")}`) : appPath("/profiler");
}

export function profilerDashboardPath(id: string): string {
  return appPath(`/profiler/dashboards/${encodeURIComponent(id)}`);
}

export function profilerSessionPath(id: number | string): string {
  return appPath(`/profiler/sessions/${id}`);
}

export function profilerCapturePath(id: string): string {
  return appPath(`/profiler/captures/${encodeURIComponent(id)}`);
}

export function machinesPath(sub = ""): string {
  return sub ? appPath(`/machines/${sub.replace(/^\/+/u, "")}`) : appPath("/machines");
}

export function accountPath(sub = ""): string {
  return sub ? appPath(`/account/${sub.replace(/^\/+/u, "")}`) : appPath("/account");
}

export function orgsPath(orgId?: number | string, section?: string, sub?: string): string {
  if (orgId === undefined) {
    return appPath("/orgs");
  }
  const base = appPath(`/orgs/${orgId}`);
  if (!section) {
    return base;
  }
  return sub ? `${base}/${section}/${sub}` : `${base}/${section}`;
}

export function routeArea(pathname: string): AppArea {
  if (pathname === APP || pathname === `${APP}/`) {
    return "home";
  }
  if (pathname.startsWith(`${APP}/debug`)) {
    return "debugger";
  }
  if (pathname.startsWith(`${APP}/profiler`)) {
    return "profiler";
  }
  if (pathname.startsWith(`${APP}/machines`)) {
    return "machines";
  }
  if (pathname.startsWith(`${APP}/orgs`)) {
    return "orgs";
  }
  if (pathname.startsWith(`${APP}/account`) || pathname.startsWith(`${APP}/projects`)) {
    return "account";
  }
  return "auth";
}

export function isWorkspaceRoute(pathname: string): boolean {
  return (
    pathname.startsWith(`${APP}/debug/s/`) ||
    pathname.startsWith(`${APP}/profiler/dashboards/`) ||
    pathname.startsWith(`${APP}/profiler/sessions/`) ||
    pathname.startsWith(`${APP}/profiler/captures/`)
  );
}
