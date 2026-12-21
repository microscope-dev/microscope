import { useLocation, useNavigate, useParams } from "@solidjs/router";
import { createMemo, createSignal, For, Show } from "solid-js";

import { isRecord } from "../api";
import { SignedIn } from "../auth/SignedIn";
import { Board, download, type Source } from "../dashboards/Board";
import capture from "../dashboards/capture.json";
import { Editor } from "../dashboards/editor";
import { linkedFocus, withoutFocus } from "../dashboards/focus";
import type { Dashboard } from "../dashboards/model";
import { Catalog } from "../dashboards/packages/Catalog";
import { previousHour, type Scope } from "../dashboards/sql";
import { starters } from "../dashboards/starters";
import { parseDashboard } from "../dashboards/validate";
import { ALL } from "../home/sections";
import { dashboardFilters } from "../links";
import { fetchOrgs, fetchProjects, type Project } from "../orgs/api";
import { createLoad } from "../profiler/async";
import { openCloud } from "../profiler/cloud";
import { Button } from "../ui/Button";
import { ErrorState, LoadingState } from "../ui/States";
import { decode, int, timeRange } from "../url";
import { fetchDashboard, fetchSession, type Session } from "./saved";
import { SavedControls } from "./SavedControls";

import styles from "../dashboards/board.module.css";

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
async function load(kind: Kind, id: string, search: string, signal: AbortSignal): Promise<Opened> {
  const query = decode(
    {
      ...dashboardFilters,
      org: int(0),
      owner: int(0),
      range: timeRange({ kind: "relative", seconds: 3600 }),
    },
    search,
  );
  const saved: Opened["saved"] = {};
  let definition: Dashboard;
  let scope: Scope = { org: query.org };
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
    definition = await parseDashboard(JSON.stringify(captureId ? capture : starters.get(id)));
    if (id === "profile-comparison") scope.compare = previousHour;
  } else {
    const board = await fetchDashboard(id, query.org);
    if (board.locked) throw new Error("You no longer have access to this dashboard's sources.");
    definition = board.definition;
    scope = savedScope(board.orgId, board.projectId, board.scope);
    fixed = scope.project !== undefined;
    saved.id = id;
    if (board.canEdit && !board.builtin) saved.revision = board.revision;
  }
  if (captureId) {
    if (kind === "capture" && query.owner) scope.org = query.owner;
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
  if (!saved.session) {
    if (!fixed && query.project) scope.project = query.project;
    if (query.machine) scope.machine = query.machine;
    if (query.service) scope.service = query.service;
    if (query.environment) scope.environment = query.environment;
    if (query.range.kind === "absolute") {
      scope.fromNs = String(BigInt(query.range.startMs) * 1000000n);
      scope.toNs = String(BigInt(query.range.endMs) * 1000000n);
    } else if (!scope.fromNs && (!scope.seconds || new URLSearchParams(search).has("range")))
      scope.seconds = query.range.seconds;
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
  const [source, bind] = createSignal(initial);
  const location = useLocation();
  const navigate = useNavigate();
  const board = createMemo(() => ({
    source: source(),
    focus: linkedFocus(props.id, location.search),
  }));
  const clearFocus = () =>
    navigate(`${location.pathname}${withoutFocus(location.search)}${location.hash}`, {
      scroll: false,
    });
  function apply(event: SubmitEvent & { currentTarget: HTMLFormElement }) {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    const scope = { ...initial.scope };
    if (!fixed) {
      delete scope.project;
      if (form.get("project")) scope.project = Number(form.get("project"));
    }
    delete scope.service;
    delete scope.environment;
    const service = String(form.get("service") ?? "").trim();
    const environment = String(form.get("environment") ?? "").trim();
    if (service) scope.service = service;
    if (environment) scope.environment = environment;
    if (form.get("window")) {
      delete scope.fromNs;
      delete scope.toNs;
      scope.seconds = Number(form.get("window"));
    }
    bind({ ...initial, scope });
  }
  return (
    <div class={styles.page}>
      <div class={styles.bar}>
        <h1>{draft().title}</h1>
        <span class={styles.space} />
        <Editor dashboard={draft()} change={edit} source={source()} />
        <Button onClick={() => download(draft())}>Export JSON</Button>
        <SavedControls
          dashboard={draft()}
          listOwner={props.opened.listOwner}
          change={edit}
          source={source()}
          live={props.id === "live"}
          {...saved}
        />
      </div>
      <Show when={saved.session && initial.kind === "cloud"}>
        <p>
          {[
            projects.find((p) => p.id === initial.scope.project)?.name ?? "All readable projects",
            initial.scope.service,
            initial.scope.environment,
          ]
            .filter(Boolean)
            .join(" · ")}
        </p>
      </Show>
      <Show when={!saved.session && initial.kind === "cloud"}>
        <form class={styles.bar} onSubmit={apply}>
          <label>
            Project{" "}
            <select name="project" disabled={fixed} value={String(initial.scope.project ?? "")}>
              <option value="">All readable projects</option>
              <For each={projects}>{(p) => <option value={String(p.id)}>{p.name}</option>}</For>
            </select>
          </label>
          <label>
            Service{" "}
            <input name="service" placeholder="All services" value={initial.scope.service ?? ""} />
          </label>
          <label>
            Environment{" "}
            <input
              name="environment"
              placeholder="All environments"
              value={initial.scope.environment ?? ""}
            />
          </label>
          <label>
            Window{" "}
            <select name="window">
              <option value="">
                {initial.scope.fromNs
                  ? "Recorded range"
                  : `Last ${(initial.scope.seconds ?? 3600) / 60} min`}
              </option>
              <option value="900">Last 15 minutes</option>
              <option value="3600">Last hour</option>
              <option value="86400">Last day</option>
            </select>
          </label>
          <Button type="submit">Apply</Button>
        </form>
      </Show>
      <Catalog />
      <Show when={board()} keyed>
        {(bound) => (
          <Board
            source={bound.source}
            dashboard={draft()}
            change={edit}
            initialFocus={bound.focus}
            clearFocus={clearFocus}
          />
        )}
      </Show>
    </div>
  );
}

function Open(props: { kind: Kind; id: string }) {
  const location = useLocation();
  // Changing a search selection must not reload the workspace and discard edits.
  const state = createLoad(
    () => ({ kind: props.kind, id: props.id, search: withoutFocus(location.search) }),
    ({ kind, id, search }, signal) => load(kind, id, search, signal),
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
