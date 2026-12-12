/** Products link through these rather than building another product's paths. */
import { type Decoded, encode, int, text } from "./url";

export const dashboardFilters = {
  project: int(0),
  service: text(""),
  machine: int(0),
  environment: text(""),
};
const scope = { org: int(0), ...dashboardFilters };

export const dashboardAt = (values: Partial<Decoded<typeof scope>> = {}) =>
  `/app/dashboards/live${encode(scope, values)}`;

export const sessionPage = (id: number) => `/app/dashboards/sessions/${id}`;

/** A saved dashboard by number, or a built-in by name, which needs the org it should show. */
export const dashboardPage = (id: string, org: number | null) =>
  `/app/dashboards/${encodeURIComponent(id)}${!org || /^\d+$/u.test(id) ? "" : `?org=${org}`}`;

export const capturePage = (id: number) => `/app/dashboards/captures/${id}`;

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
