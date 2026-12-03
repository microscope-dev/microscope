import { useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createSignal, For, Show } from "solid-js";

import { dashboardHref, fetchDashboards, fetchSessions } from "../fleet/saved";
import { SCOPE } from "../fleet/scope";
import { ago } from "../machines/api";
import { OwnerSelect, ownerName, ownerOf, useOrgs } from "../machines/parts";
import { SignedIn } from "../orgs/Frame";
import { get, list, nullable, num, record, str } from "../orgs/shape";
import { createLoad, type Loaded, shown } from "../profiler/async";
import { handOff } from "../profiler/handoff";
import { useRuntime } from "../runtime";
import { Button } from "../ui/Button";
import { EmptyState, ErrorState, LoadingState } from "../ui/States";
import { encode, int } from "../url";
import { useQuery } from "../useQuery";
import { AppPage } from "./Placeholder";

import styles from "./pages.module.css";

const listedCapture = record({
  id: num,
  name: str,
  projectName: str,
  byteLen: num,
  uploadedBy: nullable(str),
  createdAt: num,
});
const capturesList = record({ orgId: num, captures: list(listedCapture) });

export const fetchCaptures = (org: number) =>
  get(org === 0 ? "/api/captures" : `/api/captures?org=${org}`, capturesList);

const HUB = { owner: int(0) };

export const failure = <T,>(state: Loaded<T>) =>
  state.kind === "error" ? { error: state.error } : null;

export function size(bytes: number): string {
  const units = ["bytes", "KB", "MB", "GB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  return unit === 0 ? `${bytes} bytes` : `${value.toFixed(value < 10 ? 1 : 0)} ${units[unit]}`;
}

/** The Profiler hub. Local mode has no fleet, only captures opened from disk. */
export function ProfilerHub() {
  const runtime = useRuntime();
  return runtime.mode === "local" ? (
    <AppPage title="Profiler">
      <p class={styles.note}>
        <a href="/app/profiler/local">Open a .usprof capture</a> to explore it, or two to compare
        them. Captures open in this browser.
      </p>
    </AppPage>
  ) : (
    <AppPage title="Profiler">
      <SignedIn>
        <FleetHub />
      </SignedIn>
    </AppPage>
  );
}

export function Section(props: { title: string; children: JSX.Element }) {
  return (
    <section class={styles.section} aria-label={props.title}>
      <h2 class={styles.heading}>{props.title}</h2>
      {props.children}
    </section>
  );
}

/** A list that loads, or says why it could not. */
export function Listed<T>(props: {
  state: Loaded<T>;
  what: string;
  children: (value: () => T) => JSX.Element;
}) {
  return (
    <Show
      when={shown(props.state)}
      fallback={
        <Show
          when={failure(props.state)}
          fallback={<LoadingState label={`Loading ${props.what}…`} />}
        >
          {(failed) => (
            <ErrorState title={`Could not load the ${props.what}`} error={failed().error} />
          )}
        </Show>
      }
    >
      {(value) => props.children(value)}
    </Show>
  );
}

/** The cloud hub: whose fleet, a way into it, and the captures people uploaded. */
function FleetHub() {
  const [query, setQuery] = useQuery(HUB);
  const orgs = useOrgs();
  const org = () => query().owner;
  const captures = createLoad(
    () => org(),
    (owner) => fetchCaptures(owner),
  );
  const dashboards = createLoad(
    () => org(),
    (owner) => fetchDashboards(owner),
  );
  const pinned = createLoad(
    () => org(),
    async (owner) =>
      (await fetchSessions(owner)).sessions.filter((each) => each.pinStatus === "pinned"),
  );
  const liveHref = () => `/app/profiler/live${encode(SCOPE, { org: org() })}`;

  return (
    <>
      <div class={styles.toolbar}>
        <OwnerSelect
          orgs={orgs()}
          value={ownerOf(org())}
          onChange={(next) => setQuery({ owner: next ?? 0 })}
        />
        <a class={styles.primary} href={liveHref()}>
          Explore the live fleet
        </a>
      </div>
      <p class={styles.note}>
        Profiles from{" "}
        {org() === 0 ? "your machines" : `${ownerName(orgs(), ownerOf(org()))}'s machines`} as they
        record, sliced by service, version, host, or any tag.
      </p>
      <Section title="Dashboards">
        <Listed state={dashboards()} what="dashboards">
          {(found) => (
            <ul class={styles.captures} aria-label="Dashboards">
              <For each={found().dashboards}>
                {(each) => (
                  <li class={styles.capture}>
                    <a href={dashboardHref(each, org())}>{each.name}</a>
                    <span class={styles.meta}>
                      {each.builtin ? "Built in" : `by ${each.ownerUsername ?? "someone"}`}
                      {each.canEdit || each.builtin ? "" : " · view only"}
                    </span>
                  </li>
                )}
              </For>
            </ul>
          )}
        </Listed>
      </Section>
      <Section title="Pinned sessions">
        <Listed state={pinned()} what="sessions">
          {(found) => (
            <Show
              when={found().length > 0}
              fallback={
                <EmptyState title="No pinned sessions">
                  Start one from a dashboard's File menu, then pin it to keep its data past
                  retention.
                </EmptyState>
              }
            >
              <ul class={styles.captures} aria-label="Pinned sessions">
                <For each={found()}>
                  {(each) => (
                    <li class={styles.capture}>
                      <a href={`/app/profiler/sessions/${each.id}`}>
                        {each.name ?? `Session ${each.id}`}
                      </a>
                      <span class={styles.meta}>
                        {size(each.pinnedBytes)} · by {each.ownerUsername}
                      </span>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          )}
        </Listed>
      </Section>
      <Section title="Uploaded captures">
        <Show
          when={shown(captures())}
          fallback={
            <Show when={failure(captures())} fallback={<LoadingState label="Loading captures…" />}>
              {(failed) => (
                <ErrorState title="Could not load the captures" error={failed().error} />
              )}
            </Show>
          }
        >
          {(found) => (
            <Show
              when={found().captures.length > 0}
              fallback={
                <EmptyState title="No uploaded captures">
                  Upload one with <code>microscope upload trace.usprof</code>, or from{" "}
                  <code>microscope web</code>.
                </EmptyState>
              }
            >
              <ul class={styles.captures} aria-label="Uploaded captures">
                <For each={found().captures}>
                  {(each) => (
                    <li class={styles.capture}>
                      <a href={`/app/profiler/captures/${each.id}`}>{each.name}</a>
                      <span class={styles.meta}>
                        {each.projectName} · {size(each.byteLen)} ·{" "}
                        {ago(each.createdAt, Date.now())}
                        {each.uploadedBy === null ? "" : ` by ${each.uploadedBy}`}
                      </span>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          )}
        </Show>
      </Section>
      <Dropzone />
    </>
  );
}

/** Opens .usprof files in this browser without uploading them. */
function Dropzone() {
  const navigate = useNavigate();
  const [over, setOver] = createSignal(false);
  let picker: HTMLInputElement | undefined;
  const open = (files: readonly File[]) => {
    if (files.length > 0) {
      handOff(files);
      navigate("/app/profiler/local");
    }
  };
  return (
    <div
      class={styles.drop}
      data-over={over() ? "" : undefined}
      data-dropzone
      onDragOver={(event) => {
        event.preventDefault();
        setOver(true);
      }}
      onDragLeave={() => setOver(false)}
      onDrop={(event) => {
        event.preventDefault();
        setOver(false);
        open([...(event.dataTransfer?.files ?? [])]);
      }}
    >
      <h2 class={styles.heading}>Open a .usprof capture</h2>
      <p class={styles.note}>
        Drop one here to explore it, or two to compare them. They open in this browser and are not
        uploaded.
      </p>
      <input
        ref={(element) => {
          picker = element;
        }}
        type="file"
        accept=".usprof"
        multiple
        class="visually-hidden"
        aria-label="Choose capture files"
        tabindex="-1"
        onChange={(event) => open([...(event.currentTarget.files ?? [])])}
      />
      <Button onClick={() => picker?.click()}>Choose files…</Button>
    </div>
  );
}
