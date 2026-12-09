import { For, Show } from "solid-js";

import { SignedIn } from "../auth/SignedIn";
import { fetchServices } from "../data/api";
import { dashboardHref, fetchDashboards } from "../fleet/saved";
import { debugSession, profilerAt, profilerCapture, profilerSession } from "../links";
import { ago, fetchOverview } from "../machines/api";
import { OwnerSelect, ownerName, ownerOf, useOrgs } from "../machines/parts";
import { fetchProjects } from "../orgs/api";
import { get, list, num, record, str } from "../orgs/shape";
import { createLoad } from "../profiler/async";
import { EmptyState } from "../ui/States";
import { useOwner } from "./owner";
import { AppPage } from "./Placeholder";
import { fetchCaptures, Listed, Section, size } from "./ProfilerHub";

import styles from "./pages.module.css";

const active = list(record({ id: num, hostname: str, pid: num, started_at: num }));
const fetchActive = () => get("/api/debug/active", active);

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
  const orgs = useOrgs();
  const whose = useOwner(orgs);
  const org = () => whose.shown();
  const projects = createLoad(
    () => whose.org(),
    async (owner) => {
      const [allProjects, services] = await Promise.all([
        fetchProjects(),
        fetchServices(ownerOf(owner)),
      ]);
      const filtered = allProjects.filter((each) =>
        owner === 0
          ? each.org === null && each.is_unassigned !== true
          : each.org?.id === owner && each.is_unassigned !== true,
      );
      return { projects: filtered, services: services.services };
    },
  );
  const debugging = createLoad(() => 0, fetchActive);
  const pulse = createLoad(
    () => whose.org(),
    (owner) => fetchOverview(ownerOf(owner)),
  );
  const saved = createLoad(
    () => whose.org(),
    (owner) => fetchDashboards(owner),
  );
  const captures = createLoad(
    () => whose.org(),
    (owner) => fetchCaptures(owner),
  );
  const ownerQuery = () => (org() === 0 ? "" : `?owner=${org()}`);

  return (
    <>
      <div class={styles.toolbar}>
        <OwnerSelect
          orgs={orgs()}
          value={ownerOf(org())}
          onChange={(next) => whose.pick(next ?? 0)}
        />
      </div>

      <Section title="Projects">
        <Listed state={projects()} what="projects">
          {(found) => (
            <Show
              when={found().projects.length > 0}
              fallback={
                <p class={styles.note}>
                  No projects in {ownerName(orgs(), ownerOf(org()))}.{" "}
                  <a href="/app/projects">Create one</a>.
                </p>
              }
            >
              <ul class={styles.captures} aria-label="Projects">
                <For each={found().projects}>
                  {(proj) => {
                    const svcs = () =>
                      found().services.filter((each) => each.projectName === proj.name);
                    const live = () => svcs().reduce((sum, each) => sum + each.processesNow, 0);
                    return (
                      <li class={styles.capture}>
                        <a href={`/app/projects/${proj.id}`}>{proj.name}</a>
                        <span class={styles.meta}>
                          {svcs().length} {svcs().length === 1 ? "service" : "services"}
                          {live() > 0 ? ` · ${live()} live` : ""}
                        </span>
                      </li>
                    );
                  }}
                </For>
              </ul>
              <p class={styles.note}>
                <a href="/app/projects">Manage projects &amp; workspace settings</a>
              </p>
            </Show>
          )}
        </Listed>
      </Section>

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
                      <a href={debugSession(each.id)}>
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
              <a href={profilerAt({ org: org() })}>Explore the live fleet</a>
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
                      <a href={profilerSession(each.id)}>{each.name ?? `Session ${each.id}`}</a>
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
                      <a href={profilerCapture(each.id)}>{each.name}</a>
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
