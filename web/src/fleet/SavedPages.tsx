import { useLocation, useNavigate, useParams } from "@solidjs/router";
import { createMemo, createSignal, lazy, onSettled, Show, untrack } from "solid-js";

import { isRecord } from "../api";
import { SignedIn } from "../auth/SignedIn";
import { Board, type Source } from "../dashboards/Board";
import capture from "../dashboards/capture.json";
import { EditorTime } from "../dashboards/editor/time";
import { linkedFocus, linkedTrace, withoutFocus } from "../dashboards/focus";
import type { Dashboard, Rows } from "../dashboards/model";
import { previousHour, rangeOf, type Scope, windowFor } from "../dashboards/sql";
import { hostedHealth, starters } from "../dashboards/starters";
import { parseDashboard } from "../dashboards/validate";
import { ALL, sections } from "../home/sections";
import { fetchOrgs, fetchProjects, type Project } from "../orgs/api";
import { createLoad } from "../profiler/async";
import { openCloud } from "../profiler/cloud";
import type { WindowNs } from "../time/drag";
import { FixedRange } from "../time/FixedRange";
import { cadence, rangeAround, widen } from "../time/range";
import { RangePicker, TimePicker } from "../time/TimePicker";
import { zone } from "../time/zone";
import { PageHeader } from "../ui/PageFrame";
import { ErrorState, LoadingState } from "../ui/States";
import { decode, encode, int, text, type TimeRange, timeRange } from "../url";
import { fetchDashboard, fetchSession, type Session, sessionName } from "./saved";
import { SavedControls } from "./SavedControls";
import { ScopeFilters } from "./ScopeFilters";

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

function Workspace(props: { opened: Opened; id: string }) {
  const { definition, source: initial, projects, saved, fixed } = props.opened;
  const [draft, edit] = createSignal(definition);
  const [editing, setEditing] = createSignal(false);
  const [paused, pause] = createSignal<number | null>(null);
  const cloud = initial.kind === "cloud";
  const filters = cloud && !saved.session;
  const base = initial.scope;
  const schema = {
    project: int(base.project ?? 0),
    machine: int(base.machine ?? 0),
    service: text(base.service),
    environment: text(base.environment),
    range: timeRange(rangeOf(base)),
  };
  const location = useLocation();
  const navigate = useNavigate();
  const source = createMemo((): Source => {
    if (!cloud) return initial;
    const { project, machine, service, environment, range } = decode(schema, location.search);
    const scope: Scope = { org: base.org };
    if (base.compare) scope.compare = base.compare;
    if (fixed && base.project) scope.project = base.project;
    else if (project && filters) scope.project = project;
    // An investigation is fixed apart from the time to zoom in on.
    const from = filters ? { machine, service, environment } : base;
    if (from.machine) scope.machine = from.machine;
    if (from.service) scope.service = from.service;
    if (from.environment) scope.environment = from.environment;
    const pausedMs = paused();
    if (pausedMs !== null) scope.pausedMs = pausedMs;
    if (range.kind === "relative") scope.seconds = range.seconds;
    else if (range.kind === "today") scope.today = true;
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
  const range = () => rangeOf(source().scope);
  const zoomed = () => !schema.range.equal(range(), schema.range.fallback);
  // The board stays mounted while only the time changes, so charts update in place.
  const board = createMemo(() => {
    const { project, machine, service, environment } = source().scope;
    const focus = linkedFocus(props.id, location.search);
    return JSON.stringify([project, machine, service, environment, focus]);
  });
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
        range: rangeOf({ ...source().scope, ...data }),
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
    // What the page was opened with. Choosing another span only changes the address.
    const { search, state } = untrack(() => ({ search: location.search, state: location.state }));
    const { span } = decode({ span: text() }, search);
    const previous = isRecord(state) ? state.fromDashboard : undefined;
    const fromBoard = typeof previous === "string";
    const parent = untrack(() => location.pathname) + (fromBoard ? previous : withoutFocus(search));
    onSettled(() => {
      document.querySelector("main")?.scrollTo(0, 0);
    });
    const { scope } = untrack(source);
    return (
      <>
        <PageHeader
          parents={[
            saved.session
              ? { label: "Investigations", href: sections.Investigations }
              : { label: "Dashboards", href: sections.Dashboards },
            {
              label: saved.session ? sessionName(saved.session) : draft().title,
              href: parent,
              // Going back keeps the request filters and scroll position of that entry.
              onFollow: fromBoard
                ? (event) => {
                    event.preventDefault();
                    history.back();
                  }
                : undefined,
            },
          ]}
          title={`Trace ${id.slice(0, 8)}`}
        />
        <TraceDetail
          scope={{ ...scope, ...windowFor(scope) }}
          trace={id}
          span={span}
          change={(selected) => {
            const next = encode({ span: text() }, { span: selected }, location.search);
            navigate(`${location.pathname}${next}`, {
              replace: true,
              scroll: false,
              state: location.state,
            });
          }}
        />
      </>
    );
  }
  // What a fixed board shows, under a title that already names the investigation or capture.
  const about = [
    saved.session && definition.title,
    initial.kind === "capture"
      ? saved.session && initial.name
      : (projects.find((p) => p.id === initial.scope.project)?.name ?? "All readable projects"),
    initial.scope.service,
    initial.scope.environment,
    initial.scope.machine && `Machine ${initial.scope.machine}`,
  ]
    .filter(Boolean)
    .join(", ");
  function open(search: string) {
    // The request filters live in this history entry. They still apply to the next one.
    navigate(`${location.pathname}${search}${location.hash}`, {
      scroll: false,
      state: { requests: history.state?.requests },
    });
  }
  function apply(scope: Scope) {
    open(
      encode(
        schema,
        {
          project: scope.project ?? 0,
          machine: scope.machine ?? 0,
          service: scope.service ?? "",
          environment: scope.environment ?? "",
          range: rangeOf(scope),
        },
        withoutFocus(location.search),
      ),
    );
  }
  function show(next: TimeRange) {
    pause(null);
    open(encode({ range: schema.range }, { range: next }, location.search));
  }
  const zoom = (window: WindowNs) => show(rangeAround(window));
  function zoomOut() {
    const next = filters
      ? widen(range(), paused() ?? Date.now(), zone())
      : zoomed()
        ? schema.range.fallback
        : null;
    if (next) show(next);
  }
  const time = () => (
    <Show when={filters}>
      <RangePicker range={range()} change={show} paused={paused()} />
    </Show>
  );
  return (
    <EditorTime value={time}>
      <div class={[styles.page, Boolean(detail()) && styles.fill]}>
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
                <div data-saved={saved.session ? "session" : undefined}>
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
                <Show when={!filters && (about || cloud)}>
                  <div class={styles.toolbar}>
                    <span>{about}</span>
                    <Show when={cloud}>
                      <div class={styles.bar}>
                        <FixedRange
                          range={range()}
                          zoomed={zoomed()}
                          reset={() => show(schema.range.fallback)}
                        />
                      </div>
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
                    <TimePicker range={range()} change={show} paused={paused()} pause={pause} />
                  </div>
                </Show>
                <Show when={board()} keyed>
                  <Board
                    openTrace={openTrace}
                    source={source()}
                    dashboard={draft()}
                    change={edit}
                    editing={editing()}
                    every={paused() === null ? cadence(range(), Date.now(), zone()) : null}
                    zoom={zoom}
                    zoomOut={zoomOut}
                    initialFocus={linkedFocus(props.id, location.search)}
                    clearFocus={clearFocus}
                  />
                </Show>
              </>
            }
          >
            {(id) => <Detail id={id} />}
          </Show>
        </Show>
      </div>
    </EditorTime>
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
