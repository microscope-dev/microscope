import { For, Show } from "solid-js";

import { dashboardHref, fetchDashboards } from "../fleet/saved";
import { SCOPE } from "../fleet/scope";
import { ago, fetchOverview } from "../machines/api";
import { OwnerSelect, ownerName, ownerOf, useOrgs } from "../machines/parts";
import { SignedIn } from "../orgs/Frame";
import { get, list, num, record, str } from "../orgs/shape";
import { createLoad } from "../profiler/async";
import { EmptyState } from "../ui/States";
import { encode, int } from "../url";
import { useQuery } from "../useQuery";
import { AppPage } from "./Placeholder";
import { fetchCaptures, Listed, Section, size } from "./ProfilerHub";

import styles from "./pages.module.css";

const active = list(record({ id: num, hostname: str, pid: num, started_at: num }));
const fetchActive = () => get("/api/debug/active", active);

const HOME = { owner: int(0) };

/** /app in the cloud: a few links into what someone was doing, and how the fleet is. */
export function HomePage() {
  return (
    <AppPage title="Home">
      <SignedIn>
        <Launcher />
      </SignedIn>
    </AppPage>
  );
}

function Launcher() {
  const [query, setQuery] = useQuery(HOME);
  const orgs = useOrgs();
  const org = () => query().owner;
  const debugging = createLoad(() => 0, fetchActive);
  const pulse = createLoad(
    () => org(),
    (owner) => fetchOverview(ownerOf(owner)),
  );
  const saved = createLoad(
    () => org(),
    (owner) => fetchDashboards(owner),
  );
  const captures = createLoad(
    () => org(),
    (owner) => fetchCaptures(owner),
  );
  const ownerQuery = () => (org() === 0 ? "" : `?owner=${org()}`);

  return (
    <>
      <div class={styles.toolbar}>
        <OwnerSelect
          orgs={orgs()}
          value={ownerOf(org())}
          onChange={(next) => setQuery({ owner: next ?? 0 })}
        />
      </div>

      <Section title="Debugging">
        <Listed state={debugging()} what="debug sessions">
          {(found) => (
            <Show
              when={found().length > 0}
              fallback={
                <p class={styles.note}>
                  No debug session running. <a href="/app/debug/start">Start one</a>.
                </p>
              }
            >
              <ul class={styles.captures} aria-label="Running debug sessions">
                <For each={found()}>
                  {(each) => (
                    <li class={styles.capture}>
                      <a href={`/app/debug/s/${each.id}`}>
                        Resume {each.hostname} pid {each.pid}
                      </a>
                      <span class={styles.meta}>started {ago(each.started_at, Date.now())}</span>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          )}
        </Listed>
      </Section>

      <Section title="Fleet">
        <Listed state={pulse()} what="the fleet">
          {(found) => (
            <p class={styles.note} data-pulse>
              <a href={`/app/machines${ownerQuery()}`}>
                {found().total.live} machine{found().total.live === 1 ? "" : "s"} online
              </a>
              {found().total.quiet > 0 ? ` · ${found().total.quiet} quiet` : ""}
              {found().total.stopped > 0 ? ` · ${found().total.stopped} stopped` : ""} in{" "}
              {ownerName(orgs(), ownerOf(org()))}.{" "}
              <a href={`/app/profiler/live${encode(SCOPE, { org: org() })}`}>
                Explore the live fleet
              </a>
            </p>
          )}
        </Listed>
      </Section>

      <Section title="Dashboards">
        <Listed state={saved()} what="dashboards">
          {(found) => (
            <ul class={styles.captures} aria-label="Dashboards">
              <For each={found().dashboards}>
                {(each) => (
                  <li class={styles.capture}>
                    <a href={dashboardHref(each, org())}>{each.name}</a>
                    <span class={styles.meta}>
                      {each.builtin ? "Built in" : `by ${each.ownerUsername ?? "someone"}`}
                    </span>
                  </li>
                )}
              </For>
            </ul>
          )}
        </Listed>
      </Section>

      <Section title="Recent sessions">
        <Listed state={saved()} what="sessions">
          {(found) => (
            <Show
              when={found().recentSessions.length > 0}
              fallback={
                <EmptyState title="No investigation sessions yet">
                  Open a dashboard and choose Start an investigation session from its File menu.
                </EmptyState>
              }
            >
              <ul class={styles.captures} aria-label="Recent sessions">
                <For each={found().recentSessions.slice(0, 5)}>
                  {(each) => (
                    <li class={styles.capture}>
                      <a href={`/app/profiler/sessions/${each.id}`}>
                        {each.name ?? `Session ${each.id}`}
                      </a>
                      <span class={styles.meta}>
                        {each.pinStatus === "pinned" ? `Pinned · ${size(each.pinnedBytes)} · ` : ""}
                        opened {ago(each.lastOpenedAt, Date.now())}
                      </span>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          )}
        </Listed>
      </Section>

      <Section title="Recent captures">
        <Listed state={captures()} what="captures">
          {(found) => (
            <Show
              when={found().captures.length > 0}
              fallback={
                <EmptyState title="No uploaded captures">
                  Upload one with <code>microscope upload trace.usprof</code>.
                </EmptyState>
              }
            >
              <ul class={styles.captures} aria-label="Recent captures">
                <For each={found().captures.slice(0, 5)}>
                  {(each) => (
                    <li class={styles.capture}>
                      <a href={`/app/profiler/captures/${each.id}`}>{each.name}</a>
                      <span class={styles.meta}>
                        {each.projectName} · {ago(each.createdAt, Date.now())}
                      </span>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          )}
        </Listed>
      </Section>
      <p class={styles.note}>
        <a href={`/app/profiler${ownerQuery()}`}>Everything in the Profiler</a>
      </p>
    </>
  );
}
