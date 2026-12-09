import { For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { SignedIn } from "../auth/SignedIn";
import { debugSession, machinePage, profilerAt, profilerSession } from "../links";
import { ago } from "../machines/api";
import {
  type DebugSession,
  fetchAllSessions,
  fetchDebugSessions,
  fetchOwners,
  fetchVisits,
  type OwnedSession,
  type Owner,
} from "./api";
import { FleetPanel } from "./Fleet";
import { Empty, Panel } from "./Panel";
import { KIND_LABEL, visitHref, visitName } from "./visited";

import styles from "./home.module.css";

const SESSIONS_SHOWN = 6;
const DEBUG_SHOWN = 6;

/** "in 3 days" from epoch seconds, against now in milliseconds. */
function until(seconds: number, nowMs: number): string {
  const hours = Math.max(0, Math.round((seconds * 1000 - nowMs) / 3_600_000));
  if (hours < 24) {
    return hours <= 1 ? "within the hour" : `in ${hours} hours`;
  }
  const days = Math.round(hours / 24);
  return `in ${days} day${days === 1 ? "" : "s"}`;
}

/**
 * The owners every panel shares, fetched once. A failed fetch is forgotten, so a panel's retry
 * asks again.
 */
function sharedOwners(): () => Promise<Owner[]> {
  let shared: Promise<Owner[]> | null = null;
  return () => {
    const asked = shared ?? fetchOwners();
    shared = asked;
    asked.catch(() => {
      if (shared === asked) {
        shared = null;
      }
    });
    return asked;
  };
}

/** Whether sessions come from more than one owner, so each row should say whose it is. */
const manyOwners = (sessions: readonly OwnedSession[]) =>
  new Set(sessions.map((each) => each.owner.org)).size > 1;

function SessionRow(props: { each: OwnedSession; manyOwners: boolean }) {
  const session = () => props.each.session;
  const keep = () =>
    session().pinStatus === "pinned"
      ? "Pinned"
      : session().keptAt === null && session().expiresAt !== null
        ? `Expires ${until(session().expiresAt ?? 0, Date.now())}`
        : null;
  return (
    <li class={styles.row}>
      <span class={styles.main}>
        <span class={styles.name}>
          <a href={profilerSession(session().id)}>{session().name ?? `Session ${session().id}`}</a>
          <Show when={session().captureId !== undefined && session().captureId !== null}>
            <span class={styles.badge}>Capture</span>
          </Show>
          <Show when={keep()}>
            {(text) => (
              <span class={styles.badge} data-tone={text() === "Pinned" ? "ok" : "warn"}>
                {text()}
              </span>
            )}
          </Show>
        </span>
        <span class={styles.meta}>
          {session().isOwner ? "You" : session().ownerUsername}
          {props.manyOwners ? ` · ${props.each.owner.name}` : ""} · opened{" "}
          {ago(session().lastOpenedAt, Date.now())}
        </span>
      </span>
    </li>
  );
}

function SessionsPanel(props: { owners: () => Promise<Owner[]> }) {
  const load = useLoad(async () => fetchAllSessions(await props.owners()));
  return (
    <Panel title="Profiling sessions" more={{ href: "/app/profiler", label: "Open the Profiler" }}>
      <Loaded load={load} what="profiling sessions">
        {(found) => (
          <Show
            when={found().length > 0}
            fallback={
              <Empty action={{ href: profilerAt(), label: "Explore the live fleet" }}>
                No saved sessions yet. In the live fleet, choose Start an investigation session from
                the File menu to keep what you are looking at.
              </Empty>
            }
          >
            <ul class={styles.list} aria-label="Profiling sessions">
              <For each={found().slice(0, SESSIONS_SHOWN)}>
                {(each) => <SessionRow each={each} manyOwners={manyOwners(found())} />}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
    </Panel>
  );
}

function DebugRow(props: { each: DebugSession }) {
  const each = () => props.each;
  return (
    <li class={styles.row}>
      <span class={styles.main}>
        <span class={styles.name}>
          <Show
            when={each().live}
            fallback={<a href={machinePage(each().machine)}>{each().hostname}</a>}
          >
            <a href={debugSession(each().id)}>{each().hostname}</a>
            <span class={styles.badge} data-tone="ok">
              Live
            </span>
          </Show>
        </span>
        <span class={styles.meta}>
          pid {each().pid} · {each().project_name} ·{" "}
          {each().live
            ? `started ${ago(each().started_at, Date.now())}`
            : each().ended_at === null
              ? "disconnected"
              : `ended ${ago(each().ended_at ?? 0, Date.now())}`}
        </span>
      </span>
      <Show when={each().live}>
        <a
          class={styles.action}
          href={debugSession(each().id)}
          aria-label={`Resume ${each().hostname} pid ${each().pid}`}
        >
          Resume
        </a>
      </Show>
    </li>
  );
}

function DebugPanel() {
  const load = useLoad(fetchDebugSessions);
  return (
    <Panel title="Debug sessions">
      <Loaded load={load} what="debug sessions">
        {(found) => (
          <Show
            when={found().length > 0}
            fallback={
              <Empty action={{ href: "/app/debug/start", label: "Start debugging" }}>
                You have not debugged anything lately. Attach to a process on one of your machines
                to step through it live.
              </Empty>
            }
          >
            <ul class={styles.list} aria-label="Debug sessions">
              <For each={found().slice(0, DEBUG_SHOWN)}>{(each) => <DebugRow each={each} />}</For>
            </ul>
          </Show>
        )}
      </Loaded>
    </Panel>
  );
}

function RecentPanel() {
  const load = useLoad(fetchVisits);
  return (
    <Panel title="Recently visited">
      <Loaded load={load} what="recent pages">
        {(found) => (
          <Show
            when={found().visits.length > 0}
            fallback={
              <Empty>
                Sessions, dashboards, machines, and projects you open show up here, so you can pick
                up where you left off.
              </Empty>
            }
          >
            <ul class={styles.list} aria-label="Recently visited">
              <For each={found().visits}>
                {(visit) => (
                  <li class={styles.row}>
                    <span class={styles.main}>
                      <a class={styles.name} href={visitHref(visit)}>
                        {visitName(visit)}
                      </a>
                      <span class={styles.meta}>
                        {KIND_LABEL[visit.kind]} · {visit.org_name} ·{" "}
                        {ago(visit.visited_at, Date.now())}
                      </span>
                    </span>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
    </Panel>
  );
}

/**
 * /app in the cloud: what is running, what you were in the middle of, and a way into each.
 * Fleets and sessions span every org the person is in, so nothing hides behind a picker.
 */
export function HomePage() {
  const owners = sharedOwners();
  return (
    <div class={styles.page}>
      <div class={styles.header}>
        <h1 class={styles.title}>Home</h1>
        <nav class={styles.actions} aria-label="Start something">
          <a class={styles.action} href="/app/debug/start">
            Start debugging
          </a>
          <a class={styles.action} href="/app/profiler">
            Open a capture
          </a>
          <a class={styles.action} href="/app/machines/add">
            Add a machine
          </a>
        </nav>
      </div>
      <SignedIn>
        <div class={styles.grid}>
          <div class={styles.column}>
            <FleetPanel owners={owners} />
            <SessionsPanel owners={owners} />
          </div>
          <div class={styles.column}>
            <DebugPanel />
            <RecentPanel />
          </div>
        </div>
      </SignedIn>
    </div>
  );
}
