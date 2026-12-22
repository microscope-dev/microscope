import { ApiError, failure, isRecord, reportUnauthorized, sendJson } from "../api";
import type { Dashboard } from "../dashboards/model";
import { rangeOf, type Scope, windowFor } from "../dashboards/sql";
import { parseDashboard } from "../dashboards/validate";
import { dashboardPage } from "../links";
import { fetchOrgs } from "../orgs/api";
import {
  bool,
  type Check,
  type Checked,
  expectShape,
  get,
  list,
  nullable,
  num,
  record,
  str,
} from "../orgs/shape";
import { fleetBody } from "./body";

const storage = record({ pinnedBytes: num, pinCapBytes: num, detailDays: num, sessionDays: num });
const dashboard = record({
  id: str,
  builtin: bool,
  orgId: num,
  projectId: nullable(num),
  name: str,
  description: str,
  ownerUsername: nullable(str),
  canEdit: bool,
  locked: bool,
  scope: isRecord,
  updatedAt: nullable(num),
});

const session = record({
  id: num,
  orgId: num,
  projectId: nullable(num),
  captureId: nullable(num),
  ownerUsername: str,
  isOwner: bool,
  name: nullable(str),
  layout: isRecord,
  scope: isRecord,
  keptAt: nullable(num),
  pinStatus: str,
  pinnedBytes: num,
  pinAttempt: (value): value is string | undefined => value === undefined || str(value),
  expiresAt: nullable(num),
  lastOpenedAt: num,
  createdAt: num,
  locked: bool,
});
export type Session = Checked<typeof session>;
export const sessionName = (each: Session) => each.name ?? `Investigation ${each.id}`;

const dashboards = record({
  orgId: num,
  dashboards: list(dashboard),
  recentSessions: list(session),
  storage,
});
const sessions = record({ orgId: num, sessions: list(session), storage });
const estimate = record({
  estimatedBytes: num,
  orgPinnedBytes: num,
  pinCapBytes: num,
  wouldExceedCap: bool,
  machineCount: num,
});
export type PinEstimate = Checked<typeof estimate>;

const orgQuery = (org: number) => (org === 0 ? "" : `?org=${org}`);
const path = (id: string) => `/api/dashboards/${encodeURIComponent(id)}`;
export const dashboardHref = (each: { id: string }, org: number) =>
  dashboardPage(each.id, org || null) + (org && /^\d+$/u.test(each.id) ? `?org=${org}` : "");

async function request(url: string, init?: RequestInit) {
  const response = await fetch(url, {
    ...init,
    headers: { Accept: "application/json", ...init?.headers },
    credentials: "same-origin",
  });
  if (response.status === 401) reportUnauthorized();
  if (!response.ok) throw await failure(response, url);
  return response;
}

/** Scope timestamps are integer nanoseconds, not JS numbers. */
async function read<T>(url: string, check: Check<T>, body?: unknown) {
  const response = await request(
    url,
    body === undefined
      ? undefined
      : {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: fleetBody(body),
        },
  );
  const result: unknown = JSON.parse(
    await response.text(),
    function (this: unknown, key: string, value: unknown, context?: { source?: string }) {
      if (
        (key === "start_time" || key === "end_time") &&
        typeof value === "number" &&
        isRecord(this) &&
        this.kind === "absolute"
      ) {
        if (!context?.source) throw new Error("Cannot read exact investigation timestamps.");
        return context.source;
      }
      return value;
    },
  );
  return expectShape(check, result, url);
}

export const fetchDashboards = (org: number) => read(`/api/dashboards${orgQuery(org)}`, dashboards);
export const fetchSessions = (org: number) => read(`/api/sessions${orgQuery(org)}`, sessions);
export const fetchSession = (id: number) => read(`/api/sessions/${id}`, session);
export const fetchPinEstimate = (id: number) => get(`/api/sessions/${id}/pin-estimate`, estimate);

function etag(response: Response) {
  const revision = response.headers.get("ETag");
  if (!revision) throw new Error("Missing dashboard revision.");
  return revision;
}

export async function fetchDashboard(id: string, org: number) {
  const response = await request(path(id) + orgQuery(org));
  const revision = etag(response);
  const definition = await parseDashboard(await response.text());
  // A shared numeric link can omit the org. Never bind it to the viewer's current fleet.
  const find = async (owner: number) =>
    (await fetchDashboards(owner)).dashboards.find((each) => each.id === id);
  let metadata = await find(org);
  if (!metadata && /^\d+$/u.test(id)) {
    const owners = [0, ...(await fetchOrgs()).map((each) => each.id)].filter(
      (owner) => owner !== org,
    );
    metadata = (await Promise.all(owners.map((owner) => find(owner)))).find(
      (each) => each !== undefined,
    );
  }
  if (!metadata) throw new ApiError(404, "Dashboard unavailable");
  return { ...metadata, definition, revision };
}

function bindings(scope: Scope, freeze: boolean) {
  const { service, environment, machine, project } = scope;
  const filters = [];
  if (service) filters.push({ dimension: "service.name", value: service });
  if (environment) filters.push({ dimension: "deployment.environment", value: environment });
  if (machine !== undefined) filters.push({ dimension: "host.id", value: String(machine) });
  const range = rangeOf(scope);
  // Services keeps no range that starts at midnight, and none under a minute.
  const seconds = range.kind === "relative" ? Math.max(60, range.seconds) : 86_400;
  const { fromNs = 0, toNs = 0 } = windowFor({ ...scope, seconds: scope.seconds ?? 3600 });
  return {
    filters,
    compare: scope.compare,
    project_ids: project === undefined ? [] : [project],
    time_range:
      freeze || range.kind === "absolute"
        ? { kind: "absolute", start_time: BigInt(fromNs), end_time: BigInt(toNs) }
        : { kind: "relative", duration_secs: seconds },
  };
}

export async function createDashboard(scope: Scope, project: number | null, definition: Dashboard) {
  const bound = project === null ? scope : { ...scope, project };
  const query = new URLSearchParams({ scope: fleetBody(bindings(bound, false)) });
  if (scope.org) query.set("org", String(scope.org));
  if (project !== null) query.set("project", String(project));
  const response = await request(`/api/dashboards?${query}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(definition),
  });
  const id = /^\/api\/dashboards\/(\d+)$/u.exec(response.headers.get("Location") ?? "")?.[1];
  if (!id) throw new Error("Missing new dashboard location.");
  return { id, revision: etag(response) };
}

export async function updateDashboard(id: string, revision: string, definition: Dashboard) {
  const response = await request(path(id), {
    method: "PATCH",
    headers: { "Content-Type": "application/json", "If-Match": revision },
    body: JSON.stringify(definition),
  });
  return etag(response);
}
export const deleteDashboard = (id: string) => sendJson("DELETE", path(id));

export const createSession = (scope: Scope, layout: Dashboard, id?: string) =>
  read("/api/sessions", session, {
    org_id: scope.org || undefined,
    project_id: scope.project,
    ...(id && /^\d+$/u.test(id) ? { source_dashboard_id: Number(id) } : { source_builtin: id }),
    layout,
    scope: bindings(scope, true),
  });
export const keepSession = (id: number, name: string, pin: boolean) =>
  read(`/api/sessions/${id}/keep`, session, { ...(name.trim() ? { name } : {}), pin });
export const unpinSession = async (id: number) => {
  await sendJson("POST", `/api/sessions/${id}/unpin`);
};
