/**
 * Links from one product into another, such as from a metric spike to the Profiler at that
 * time. Products link through these rather than building another product's paths.
 */
import { SCOPE, type Scope } from "./fleet/scope";
import { encode } from "./url";

/** The live fleet profile, sliced by org, time range, dimension filters, and function. */
export const profilerAt = (scope: Partial<Pick<Scope, "org" | "range" | "filter" | "fn">> = {}) =>
  `/app/profiler/live${encode(SCOPE, scope)}`;

export const profilerSession = (id: number) => `/app/profiler/sessions/${id}`;

/** A saved dashboard by number, or a built-in by name, which needs the org it should show. */
export const profilerDashboard = (id: string, org: number | null) =>
  `/app/profiler/dashboards/${encodeURIComponent(id)}${org === null || /^\d+$/u.test(id) ? "" : `?org=${org}`}`;

export const profilerCapture = (id: number) => `/app/profiler/captures/${id}`;

export const debugSession = (id: number | string) =>
  `/app/debug/s/${encodeURIComponent(String(id))}`;

export const machinePage = (id: number) => `/app/machines/${id}`;

/** The machine list for an owner (null is personal), narrowed to one environment. */
export const machinesAt = (org: number | null, environment = "") => {
  const params = new URLSearchParams();
  if (org !== null) {
    params.set("owner", String(org));
  }
  if (environment !== "") {
    params.set("env", environment);
  }
  const query = params.toString();
  return query === "" ? "/app/machines" : `/app/machines?${query}`;
};

export const projectPage = (id: number) => `/app/projects/${id}`;
