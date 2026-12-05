/**
 * Saved dashboards and investigation sessions: services' records, and the mapping between the
 * workspace's URL state and the scope and version-3 layout services stores
 * (services/src/server/views/layout.rs). The URL stays the one source of truth; a saved view
 * opens by writing its scope and layout into the URL.
 */
import { isRecord, sendJson } from "../api";
import { type Layout, type LayoutNode, parseLayout } from "../dock/layout";
import {
  bool,
  type Check,
  type Checked,
  get,
  list,
  nullable,
  num,
  record,
  send,
  str,
} from "../orgs/shape";
import type { Filter, TimeRange } from "../url";
import {
  type Compare,
  LEAST_SECONDS,
  type Refresh,
  SCOPE,
  type Scope,
  SERVER_REFRESH,
} from "./scope";
import { DEFAULT_BREAKDOWN, PANE, VIEW } from "./view";

const json: Check<unknown> = (value): value is unknown => value !== undefined;
const optional =
  <T>(check: Check<T>): Check<T | undefined> =>
  (value): value is T | undefined =>
    value === undefined || check(value);

const storage = record({
  pinnedBytes: num,
  pinCapBytes: num,
  detailDays: num,
  sessionDays: num,
});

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
  layout: json,
  scope: json,
  updatedAt: nullable(num),
});
export type Dashboard = Checked<typeof dashboard>;

const session = record({
  id: num,
  orgId: num,
  projectId: nullable(num),
  captureId: optional(nullable(num)),
  ownerUsername: str,
  isOwner: bool,
  name: nullable(str),
  layout: json,
  scope: json,
  keptAt: nullable(num),
  pinStatus: str,
  pinnedBytes: num,
  pinAttempt: optional(str),
  expiresAt: nullable(num),
  lastOpenedAt: num,
  createdAt: num,
  locked: bool,
});
export type Session = Checked<typeof session>;

const dashboards = record({
  orgId: num,
  dashboards: list(dashboard),
  recentSessions: list(session),
  storage,
});
export type Dashboards = Checked<typeof dashboards>;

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

export const fetchDashboards = (org: number) => get(`/api/dashboards${orgQuery(org)}`, dashboards);
/** A built-in dashboard's id is a name, which services looks up in the given org. */
export const fetchDashboard = (id: string, org: number) =>
  get(`/api/dashboards/${encodeURIComponent(id)}${orgQuery(org)}`, dashboard);
/** A built-in dashboard is the same in every org, so its link names the org. */
export const dashboardHref = (each: Dashboard, org: number) =>
  `/app/profiler/dashboards/${encodeURIComponent(each.id)}${each.builtin && org !== 0 ? `?org=${org}` : ""}`;

export const fetchSessions = (org: number) => get(`/api/sessions${orgQuery(org)}`, sessions);
export const fetchSession = (id: number) => get(`/api/sessions/${id}`, session);
export const fetchPinEstimate = (id: number) => get(`/api/sessions/${id}/pin-estimate`, estimate);

/** What saving a view sends: the scope and layout, as services stores them. */
export interface SavedForm {
  scope: Record<string, unknown>;
  layout: Record<string, unknown>;
}

export const createDashboard = (
  org: number,
  project: number | null,
  name: string,
  form: SavedForm,
) =>
  send(
    "POST",
    "/api/dashboards",
    {
      ...(org === 0 ? {} : { org_id: org }),
      ...(project === null ? {} : { project_id: project }),
      name,
      ...form,
    },
    dashboard,
  );
export const updateDashboard = (id: string, change: { name?: string } & Partial<SavedForm>) =>
  send("PATCH", `/api/dashboards/${encodeURIComponent(id)}`, change, dashboard);
export const deleteDashboard = async (id: string) => {
  await sendJson("DELETE", `/api/dashboards/${encodeURIComponent(id)}`);
};

export const createSession = (org: number, form: SavedForm) =>
  send("POST", "/api/sessions", { ...(org === 0 ? {} : { org_id: org }), ...form }, session);
/** Keeps a session past its expiry and, with pin, holds its data past retention. */
export const keepSession = (id: number, name: string, pin: boolean) =>
  send("POST", `/api/sessions/${id}/keep`, { ...(name.trim() ? { name } : {}), pin }, session);
export const unpinSession = async (id: number) => {
  await sendJson("POST", `/api/sessions/${id}/unpin`);
};

/** The pane kinds services knows the fleet workspace's panes by. */
const KIND: Record<string, string> = {
  [PANE.overTime]: "fleet-over-time",
  [PANE.machines]: "fleet-by-machine",
  [PANE.breakdown]: "fleet-breakdown",
  [PANE.flame]: "fleet-flame",
  [PANE.functions]: "fleet-functions",
  [PANE.tree]: "fleet-tree",
};
const PANE_OF = new Map(Object.entries(KIND).map(([pane, kind]) => [kind, pane]));
const KNOWN = new Set(Object.keys(KIND));

/** How the saved layout shows its panes, beside their arrangement. */
export interface Look {
  layout: Layout;
  tree: "top" | "bottom";
  bd: string;
}

/** The workspace's layout in services' version-3 shape. Every pane follows the scope bar. */
export function layoutForm(look: Look): Record<string, unknown> {
  const panes: Record<string, unknown> = {};
  let ids = 0;
  let splits = 0;
  let groups = 0;
  const paneId = new Map<string, string>();
  const paneOf = (pane: string) => {
    const known = paneId.get(pane);
    if (known) {
      return known;
    }
    const id = `p${ids}`;
    ids += 1;
    paneId.set(pane, id);
    const params: Record<string, unknown> = { link: "l0" };
    if (pane === PANE.breakdown) {
      params.dimension = look.bd;
    }
    if (pane === PANE.tree) {
      params.direction = look.tree;
    }
    panes[id] = { kind: KIND[pane], key: "l0", params };
    return id;
  };
  let focused = "";
  const node = (each: LayoutNode): Record<string, unknown> => {
    if (each.kind === "group") {
      const id = `g${groups}`;
      groups += 1;
      focused ||= id;
      return {
        type: "group",
        id,
        tabs: each.panes.map(paneOf),
        active: paneOf(each.active),
      };
    }
    const id = `s${splits}`;
    splits += 1;
    return {
      type: "split",
      id,
      axis: each.dir,
      children: each.children.map((child, at) => ({
        weight: each.sizes[at] ?? 0,
        node: node(child),
      })),
    };
  };
  const layout = look.layout ?? VIEW.layout.fallback;
  if (!layout) {
    throw new Error("the fleet workspace always has a layout");
  }
  const root = node(layout);
  return {
    version: 3,
    layout: {
      root,
      floating: [],
      maximized: null,
      hidden: [],
      focused,
      panes,
      links: { l0: { scope: "bar" } },
      next: ids,
    },
  };
}

/**
 * The workspace's look from a version-3 layout. Panes this workspace does not have are
 * dropped; a layout with none of its panes opens the default one.
 */
export function lookOf(raw: unknown): Look {
  const inner = isRecord(raw) && isRecord(raw.layout) ? raw.layout : {};
  const panes = isRecord(inner.panes) ? inner.panes : {};
  let tree: Look["tree"] = "top";
  let bd = DEFAULT_BREAKDOWN;
  const paneOf = (id: unknown): string | undefined => {
    const pane = typeof id === "string" ? panes[id] : undefined;
    if (!isRecord(pane) || typeof pane.kind !== "string") {
      return undefined;
    }
    const params = isRecord(pane.params) ? pane.params : {};
    if (pane.kind === KIND[PANE.tree] && params.direction === "bottom") {
      tree = "bottom";
    }
    if (pane.kind === KIND[PANE.breakdown] && typeof params.dimension === "string") {
      bd = params.dimension;
    }
    return PANE_OF.get(pane.kind);
  };
  // Builds the stored-layout shape parseLayout checks, so a saved layout is held to the same
  // rules as one from the URL.
  const tree3 = (value: unknown, depth: number): unknown => {
    if (!isRecord(value) || depth > 32) {
      return undefined;
    }
    if (value.type === "group") {
      const tabs = Array.isArray(value.tabs) ? value.tabs.map(paneOf) : [];
      const kept = tabs.filter((each) => each !== undefined);
      // A group of only unknown panes is empty; parseLayout drops it and keeps the rest.
      return { kind: "group", panes: kept, active: paneOf(value.active) ?? kept[0] ?? "" };
    }
    const children = Array.isArray(value.children) ? value.children.filter(isRecord) : [];
    return {
      kind: "split",
      dir: value.axis,
      sizes: children.map((child) => child.weight),
      children: children.map((child) => tree3(child.node, depth + 1)),
    };
  };
  const layout = parseLayout(tree3(inner.root, 0), KNOWN);
  return { layout: layout ?? VIEW.layout.fallback, tree, bd };
}

const NS_PER_MS = 1_000_000;

const filtersOf = (raw: unknown): Filter[] =>
  Array.isArray(raw)
    ? raw.flatMap((each) =>
        isRecord(each) && typeof each.dimension === "string" && typeof each.value === "string"
          ? [{ key: each.dimension, value: each.value }]
          : [],
      )
    : [];

function rangeOf(raw: unknown): TimeRange | null {
  if (!isRecord(raw)) {
    return null;
  }
  if (raw.kind === "relative" && typeof raw.duration_secs === "number") {
    return { kind: "relative", seconds: Math.max(raw.duration_secs, LEAST_SECONDS) };
  }
  if (
    raw.kind === "absolute" &&
    typeof raw.start_time === "number" &&
    typeof raw.end_time === "number"
  ) {
    // Epoch nanoseconds are past 2^53, so they arrive a little off; the nearest millisecond
    // is what the workspace sent.
    const startMs = Math.round(raw.start_time / NS_PER_MS);
    const endMs = Math.max(startMs + 1, Math.round(raw.end_time / NS_PER_MS));
    return { kind: "absolute", startMs, endMs };
  }
  return null;
}

function compareOf(raw: unknown): Compare {
  if (!isRecord(raw)) {
    return { kind: "none" };
  }
  switch (raw.kind) {
    case "previous_version":
    case "rest_of_group":
    case "custom": {
      return { kind: raw.kind };
    }
    case "shift": {
      return typeof raw.offset_secs === "number"
        ? { kind: "shift", seconds: raw.offset_secs }
        : { kind: "none" };
    }
    default: {
      return { kind: "none" };
    }
  }
}

const REFRESH_OF = new Map(
  Object.entries(SERVER_REFRESH).map(([ours, theirs]) => [theirs, ours as Refresh]),
);

const SCOPE_DEFAULTS: Scope = {
  org: SCOPE.org.fallback,
  range: SCOPE.range.fallback,
  filter: SCOPE.filter.fallback,
  fn: SCOPE.fn.fallback,
  cmp: SCOPE.cmp.fallback,
  base: SCOPE.base.fallback,
  baseRange: SCOPE.baseRange.fallback,
  refresh: SCOPE.refresh.fallback,
};

/** The workspace's scope from a services ViewScope, in the given org's URL form. */
export function scopeOf(raw: unknown, org: number): Scope {
  const view = isRecord(raw) ? raw : {};
  const cmp = compareOf(view.compare);
  const custom = cmp.kind === "custom" && isRecord(view.compare) ? view.compare : {};
  const selection = isRecord(view.selection) ? view.selection : {};
  return {
    ...SCOPE_DEFAULTS,
    org,
    range: rangeOf(view.time_range) ?? SCOPE.range.fallback,
    filter: filtersOf(view.filters),
    fn: selection.kind === "function" && typeof selection.name === "string" ? selection.name : "",
    cmp,
    base: filtersOf(custom.filters),
    baseRange: rangeOf(custom.time_range),
    refresh: (typeof view.refresh === "string" ? REFRESH_OF.get(view.refresh) : undefined) ?? "1m",
  };
}
