import { useLocation, useNavigate, useParams } from "@solidjs/router";
import { createMemo, createSignal, lazy, onSettled, Show } from "solid-js";

import { isRecord } from "../api";
import { SignedIn } from "../auth/SignedIn";
import { Board, type Source } from "../dashboards/Board";
import capture from "../dashboards/capture.json";
import { linkedFocus, linkedTrace, withoutFocus } from "../dashboards/focus";
import type { Dashboard, Rows } from "../dashboards/model";
import { previousHour, type Scope, windowFor } from "../dashboards/sql";
import { hostedHealth, starters } from "../dashboards/starters";
import { parseDashboard } from "../dashboards/validate";
import { ALL, sections } from "../home/sections";
import { fetchOrgs, fetchProjects, type Project } from "../orgs/api";
import { createLoad } from "../profiler/async";
import { openCloud } from "../profiler/cloud";
import { useBreadcrumbs } from "../shell/chrome";
import { ErrorState, LoadingState } from "../ui/States";
import { decode, encode, int, text, type TimeRange, timeRange } from "../url";
import { fetchDashboard, fetchSession, type Session, sessionName } from "./saved";
import { SavedControls } from "./SavedControls";
import { ScopeFilters } from "./ScopeFilters";
import { TimeControls } from "./TimeControls";

import styles from "../dashboards/board.module.css";

const TraceDetail = lazy(() => import("../dashboards/trace/TraceDetail"), {
  export: "TraceDetail",
});

interface Opened {
  definition: Dashboard;
  source: Source;
  listOwner: number;
  projects: Project[];
  saved: { id?: string; revision?: string; session?: Session };
  fixed: boolean;
}

function savedScope(org: number, project: number | null, raw: Record<string, unknown>): Scope {
  const scope: Scope = { org };
  const ids = raw.project_ids;
  if (Array.isArray(ids) && ids.length > 0) {
    if (ids.length !== 1 || typeof ids[0] !== "number" || (project && project !== ids[0]))
      throw new Error("Select one project for this dashboard.");
    scope.project = ids[0];
  } else if (project) scope.project = project;
  if (Array.isArray(raw.filters))
    for (const filter of raw.filters) {
      if (!isRecord(filter) || typeof filter.value !== "string")
        throw new Error("Invalid source filter");
      if (filter.dimension === "service.name") scope.service = filter.value;
      else if (filter.dimension === "deployment.environment") scope.environment = filter.value;
      else if (filter.dimension === "host.id") scope.machine = Number(filter.value);
      else throw new Error(`Unsupported source filter ${filter.dimension}`);
    }
  if (isRecord(raw.time_range) && raw.time_range.kind === "absolute") {
    scope.fromNs = String(raw.time_range.start_time);
    scope.toNs = String(raw.time_range.end_time);
  }
  if (isRecord(raw.time_range) && raw.time_range.kind === "relative")
    scope.seconds = Number(raw.time_range.duration_secs);
  if (isRecord(raw.compare)) {
    const { kind, offset_secs } = raw.compare;
    if (kind === "previous_version" || kind === "rest_of_group") scope.compare = { kind };
    else if (kind === "shift" && typeof offset_secs === "number")
      scope.compare = { kind, offset_secs };
    else throw new Error("This comparison cannot be opened here.");
  }
  return scope;
}

const pages = { board: "dashboard", session: "investigation", capture: "capture" };
type Kind = keyof typeof pages;
async function load(kind: Kind, id: string, orgId: number, signal: AbortSignal): Promise<Opened> {
  const saved: Opened["saved"] = {};
  let definition: Dashboard;
  let scope: Scope = { org: orgId };
  let fixed = false;
  let captureId = kind === "capture" ? Number(id) : null;
  if (kind === "session") {
    const session = await fetchSession(Number(id));
    if (session.locked)
      throw new Error("You no longer have access to this investigation's sources.");
    saved.session = session;
    fixed = true;
    definition = await parseDashboard(JSON.stringify(session.layout));
    scope = savedScope(session.orgId, session.projectId, session.scope);
    captureId = session.captureId;
  } else if (captureId || starters.has(id)) {
    definition = await parseDashboard(
      JSON.stringify(
        captureId ? capture : id === "service-health" ? hostedHealth : starters.get(id),
      ),
    );
    if (id === "profile-comparison") scope.compare = previousHour;
  } else {
    const board = await fetchDashboard(id, orgId);
    if (board.locked) throw new Error("You no longer have access to this dashboard's sources.");
    definition = board.definition;
    scope = savedScope(board.orgId, board.projectId, board.scope);
    fixed = scope.project !== undefined;
    saved.id = id;
    if (board.canEdit && !board.builtin) saved.revision = board.revision;
  }
  if (captureId) {
    const opened = await openCloud(String(captureId), false, signal);
    const data =
      opened.where === "browser"
        ? { name: opened.input.name, inputs: [opened.input] }
        : { name: opened.capture.name, inputs: [], server: opened.capture };
    return {
      definition,
      source: { kind: "capture", scope, captureId, ...data },
      listOwner: ALL,
      projects: [],
      saved,
      fixed: true,
    };
  }
  const [all, orgs] = await Promise.all([fetchProjects(), fetchOrgs()]);
  const org = orgs.find((o) => o.id === scope.org);
  if (scope.org && !org && !saved.session && !saved.id)
    throw new Error("This organization is unavailable.");
  const projects = all.filter((p) => (org ? p.org?.id === org.id : p.org === null));
  if (scope.project && !projects.some((p) => p.id === scope.project))
    throw new Error("This project is unavailable.");
  const name = org?.name ?? "Personal";
  return {
    definition,
    source: { name, scope, inputs: [], kind: "cloud" },
    listOwner: org?.id ?? 0,
    projects,
    saved,
    fixed,
  };
}

function windowOf(scope: Scope): TimeRange {
  return scope.fromNs && scope.toNs
    ? {
        kind: "absolute",
        startMs: Number(BigInt(scope.fromNs) / 1000000n),
        endMs: Number(BigInt(scope.toNs) / 1000000n),
      }
    : { kind: "relative", seconds: scope.seconds ?? 3600 };
}

function Workspace(props: { opened: Opened; id: string }) {
  const { definition, source: initial, projects, saved, fixed } = props.opened;
  const [draft, edit] = createSignal(definition);
  const [editing, setEditing] = createSignal(false);
  const [following, follow] = createSignal(false);
  const filters = initial.kind === "cloud" && !saved.session;
  const base = initial.scope;
  const schema = {
    project: int(base.project ?? 0),
    machine: int(base.machine ?? 0),
    service: text(base.service),
    environment: text(base.environment),
    range: timeRange(windowOf(base)),
  };
  const location = useLocation();
  const navigate = useNavigate();
  const source = createMemo((): Source => {
    if (!filters) return initial;
    const { project, machine, service, environment, range } = decode(schema, location.search);
    const scope: Scope = { org: base.org };
    if (base.compare) scope.compare = base.compare;
    if (fixed && base.project) scope.project = base.project;
    else if (project) scope.project = project;
    if (machine) scope.machine = machine;
    if (service) scope.service = service;
    if (environment) scope.environment = environment;
    if (range.kind === "relative") scope.seconds = range.seconds;
    else if (schema.range.equal(range, schema.range.fallback) && base.fromNs && base.toNs) {
      scope.fromNs = base.fromNs;
      scope.toNs = base.toNs;
    } else {
      scope.fromNs = String(BigInt(range.startMs) * 1000000n);
      scope.toNs = String(BigInt(range.endMs) * 1000000n);
    }
    return { ...initial, scope };
  });
  const available = () =>
    !filters || !source().scope.project || projects.some((p) => p.id === source().scope.project);
  const playback = {
    live: () => following() && !source().scope.fromNs,
    bindRefresh: (fn: () => void) => {
      refresh = fn;
    },
  };
  let refresh: () => void;
  const board = createMemo(() => ({
    source: source(),
    focus: linkedFocus(props.id, location.search),
  }));
  const clearFocus = () =>
    navigate(`${location.pathname}${withoutFocus(location.search)}${location.hash}`, {
      scroll: false,
    });
  const detail = createMemo(() => initial.kind === "cloud" && linkedTrace(location.search));
  function openTrace(trace: string, span: string, data: Rows) {
    const search = encode(
      { ...schema, trace: text(), span: text() },
      {
        trace,
        span,
        range: windowOf({ ...source().scope, ...data }),
      },
      location.search,
    );
    history.replaceState(
      { ...history.state, dashboardScroll: document.querySelector("main")?.scrollTop },
      "",
    );
    navigate(`${location.pathname}${search}`, { state: { fromDashboard: location.search } });
  }
  function Detail({ id }: { id: string }) {
    const { span } = decode({ span: text() }, location.search);
    const previous = isRecord(location.state) ? location.state.fromDashboard : undefined;
    const fromBoard = typeof previous === "string";
    const parent = location.pathname + (fromBoard ? previous : withoutFocus(location.search));
    useBreadcrumbs(() => ({
      parents: [
        saved.session
          ? { label: "Investigations", href: sections.Investigations }
          : { label: "Dashboards", href: sections.Dashboards },
        { label: saved.session ? sessionName(saved.session) : draft().title, href: parent },
      ],
      current: `Trace ${id.slice(0, 8)}`,
    }));
    onSettled(() => {
      document.querySelector("main")?.scrollTo(0, 0);
    });
    const scope = source().scope;
    return (
      <TraceDetail
        scope={{ ...scope, ...windowFor(scope) }}
        trace={id}
        span={span}
        change={(selected) => {
          const search = encode({ span: text() }, { span: selected }, location.search);
          navigate(`${location.pathname}${search}`, {
            replace: true,
            scroll: false,
            state: location.state,
          });
        }}
        back={() => (fromBoard ? history.back() : clearFocus())}
      />
    );
  }
  function apply(scope: Scope) {
    const search = encode(
      schema,
      {
        project: scope.project ?? 0,
        machine: scope.machine ?? 0,
        service: scope.service ?? "",
        environment: scope.environment ?? "",
        range: windowOf(scope),
      },
      withoutFocus(location.search),
    );
    navigate(`${location.pathname}${search}${location.hash}`, { scroll: false });
  }
  return (
    <div class={styles.page}>
      <Show
        when={available()}
        fallback={
          <ErrorState
            title="Cannot open dashboard"
            error={new Error("This project is unavailable.")}
          />
        }
      >
        <Show
          when={detail()}
          keyed
          fallback={
            <>
              <div class={styles.bar} data-saved={saved.session ? "session" : undefined}>
                <SavedControls
                  dashboard={draft()}
                  listOwner={props.opened.listOwner}
                  change={edit}
                  editing={editing()}
                  setEditing={setEditing}
                  source={source()}
                  live={props.id === "live"}
                  {...saved}
                />
              </div>
              <Show when={!filters}>
                <div class={styles.toolbar}>
                  <span>
                    {[
                      saved.session && definition.title,
                      initial.kind === "capture"
                        ? initial.name
                        : (projects.find((p) => p.id === initial.scope.project)?.name ??
                          "All readable projects"),
                      initial.scope.service,
                      initial.scope.environment,
                      initial.scope.machine && `Machine ${initial.scope.machine}`,
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  </span>
                  <Show when={initial.scope.fromNs && initial.scope.toNs}>
                    <span>
                      {[initial.scope.fromNs, initial.scope.toNs]
                        .map((ns) =>
                          new Date(Number(BigInt(ns ?? 0) / 1000000n))
                            .toISOString()
                            .replace("T", " ")
                            .replace("Z", ""),
                        )
                        .join(" – ")}{" "}
                      UTC
                    </span>
                  </Show>
                </div>
              </Show>
              <Show when={filters}>
                <div class={styles.toolbar} role="group" aria-label="Dashboard controls">
                  <div class={styles.filters}>
                    <ScopeFilters
                      scope={source().scope}
                      projects={projects}
                      fixed={fixed}
                      owner={props.opened.listOwner}
                      change={apply}
                    />
                  </div>
                  <TimeControls
                    scope={source().scope}
                    change={apply}
                    live={playback.live()}
                    follow={follow}
                    refresh={() => refresh()}
                  />
                </div>
              </Show>
              <Show when={board()} keyed>
                {(bound) => (
                  <Board
                    openTrace={openTrace}
                    source={bound.source}
                    dashboard={draft()}
                    change={edit}
                    editing={editing()}
                    playback={playback}
                    initialFocus={bound.focus}
                    clearFocus={clearFocus}
                  />
                )}
              </Show>
            </>
          }
        >
          {(id) => <Detail id={id} />}
        </Show>
      </Show>
    </div>
  );
}

function Open(props: { kind: Kind; id: string }) {
  const location = useLocation();
  // Scope changes rebind panel reads without discarding the dashboard draft.
  const state = createLoad(
    () => {
      const { org, owner } = decode({ org: int(0), owner: int(0) }, location.search);
      return { kind: props.kind, id: props.id, org: props.kind === "capture" ? owner : org };
    },
    ({ kind, id, org }, signal) => load(kind, id, org, signal),
  );
  const result = () => {
    const current = state();
    return current.kind === "ready" ? current.value : null;
  };
  const error = () => {
    const current = state();
    return current.kind === "error" ? current.error : null;
  };
  return (
    <Show
      when={result()}
      keyed
      fallback={
        <Show when={error()} fallback={<LoadingState label={`Opening ${pages[props.kind]}…`} />}>
          {(reason) => <ErrorState title={`Cannot open ${pages[props.kind]}`} error={reason()} />}
        </Show>
      }
    >
      {(opened) => <Workspace opened={opened} id={props.id} />}
    </Show>
  );
}

export function DashboardPage() {
  const params = useParams<{ id: string }>();
  return (
    <SignedIn>
      <Open kind="board" id={params.id} />
    </SignedIn>
  );
}
export function SessionPage() {
  const params = useParams<{ id: string }>();
  return (
    <SignedIn>
      <Open kind="session" id={params.id} />
    </SignedIn>
  );
}
export function CloudCapturePage() {
  const params = useParams<{ id: string }>();
  return (
    <SignedIn>
      <Open kind="capture" id={params.id} />
    </SignedIn>
  );
}
export function LivePage() {
  return (
    <SignedIn>
      <Open kind="board" id="live" />
    </SignedIn>
  );
}
