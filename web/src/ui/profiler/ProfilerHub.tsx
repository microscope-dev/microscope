import { useNavigate } from "@solidjs/router";
import { createEffect, createMemo, createSignal, For, Match, Show, Switch } from "solid-js";

import { checkAccount, useAccount } from "../../account";
import { dashboardsApi, formatBytes } from "../../dashboards";
import { KIND } from "../../documents";
import { ago } from "../../fleet";
import { toHref } from "../../history";
import { reload as reloadDirectory, useDirectory } from "../../orgs";
import {
  accountPath,
  profilerCapturePath,
  profilerDashboardPath,
  profilerPath,
  profilerSessionPath,
} from "../../routes";
import { useModel } from "../../store";
import { standalone } from "../../target";
import { classOf } from "../../workbench/classes";
import type { Pane, PaneId } from "../../workbench/layout";
import { useLoaded } from "../Orgs";
import { fileName } from "../paths";
import { StartBody } from "../Picker";

import styles from "../pages.module.css";

const css = classOf(styles);

export type ProfilerHubTab = "dashboards" | "sessions" | "captures" | "record";

const nowSec = () => Math.floor(Date.now() / 1000);
const RECORD_PANE: Pane = { kind: KIND.record, key: "", params: null };

export function ProfilerHub(props: { tab: ProfilerHubTab }) {
  const navigate = useNavigate();
  const account = useAccount();
  const directory = useDirectory();
  const profiles = useModel((model) => model.profiles);
  const role = useModel((model) => model.hello?.role ?? null);
  const [org, setOrg] = createSignal<number | null>(null);
  const [filter, setFilter] = createSignal("");

  createEffect(
    () => account().kind,
    (kind) => {
      if (standalone && kind === "checking") {
        void checkAccount();
      }
      if (standalone && kind === "in") {
        void reloadDirectory();
      }
    },
  );

  // In local bundled mode, jump straight from "dashboards" to "captures".
  createEffect(
    () => [standalone, props.tab] as const,
    ([isStandalone, currentTab]) => {
      if (!isStandalone && (currentTab === "dashboards" || currentTab === "sessions")) {
        navigate(toHref(profilerPath("captures")), { replace: true });
      }
    },
  );

  const orgs = createMemo(() => directory().orgs ?? []);
  const signedIn = createMemo(() => standalone && account().kind === "in");

  const dashboards = useLoaded(
    () => (signedIn() ? dashboardsApi.listDashboards(org()) : Promise.resolve(null)),
    () => `prof-dash:${signedIn()}:${org()}`,
  );

  const sessions = useLoaded(
    () => (signedIn() ? dashboardsApi.listSessions(org()) : Promise.resolve(null)),
    () => `prof-sess:${signedIn()}:${org()}`,
  );

  const query = createMemo(() => filter().trim().toLowerCase());
  const filteredDashboards = createMemo(() => {
    const list = dashboards.data()?.dashboards ?? [];
    const q = query();
    return q
      ? list.filter(
          (d) => d.name.toLowerCase().includes(q) || d.description.toLowerCase().includes(q),
        )
      : list;
  });

  const filteredSessions = createMemo(() => {
    const list = sessions.data()?.sessions ?? [];
    const q = query();
    return q
      ? list.filter((s) =>
          (s.name ?? s.capture?.name ?? `session #${s.id}`).toLowerCase().includes(q),
        )
      : list;
  });

  const recordPane = RECORD_PANE;

  return (
    <div class={css("main")} data-testid="profiler-hub">
      <div class={css("subbar")}>
        <Show when={standalone}>
          <a
            href={toHref(profilerPath())}
            class={[css("subtab"), { [css("on")]: props.tab === "dashboards" }]}
            aria-current={props.tab === "dashboards" ? "page" : undefined}
          >
            Dashboards
          </a>
          <a
            href={toHref(profilerPath("sessions"))}
            class={[css("subtab"), { [css("on")]: props.tab === "sessions" }]}
            aria-current={props.tab === "sessions" ? "page" : undefined}
          >
            Sessions
          </a>
        </Show>
        <a
          href={toHref(profilerPath("captures"))}
          class={[css("subtab"), { [css("on")]: props.tab === "captures" }]}
          aria-current={props.tab === "captures" ? "page" : undefined}
        >
          Captures (.usprof)
        </a>
        <span class={css("grow")} />
        <Show when={signedIn() && orgs().length > 0 && props.tab !== "record"}>
          <select
            class="input compact"
            aria-label="Owner filter"
            value={org() ?? ""}
            onChange={(e) =>
              setOrg(e.currentTarget.value === "" ? null : Number(e.currentTarget.value))
            }
          >
            <option value="">Personal</option>
            <For each={orgs()}>{(o) => <option value={o.id}>{o.name}</option>}</For>
          </select>
        </Show>
        <a
          href={toHref(profilerPath("record"))}
          class={`button ${props.tab === "record" ? "" : "primary"}`}
          style={{ "margin-left": "8px" }}
        >
          + Record profile
        </a>
      </div>

      <div class={css("pageScroll")}>
        <div class={css("pageInner")}>
          <Switch>
            <Match when={props.tab === "dashboards"}>
              <Show
                when={signedIn()}
                fallback={
                  <p class="muted">
                    Sign in to view fleet profiling dashboards.{" "}
                    <a href={toHref(accountPath())} class="link-button">
                      Sign in
                    </a>
                  </p>
                }
              >
                <div class={css("row")}>
                  <div>
                    <h1 class={css("heading")}>Fleet Dashboards</h1>
                    <p class="muted" style={{ margin: "2px 0 0" }}>
                      Continuous sampled CPU and syscall telemetry across your fleet.
                    </p>
                  </div>
                  <span class={css("grow")} />
                  <input
                    type="search"
                    class="input"
                    aria-label="Filter dashboards"
                    placeholder="Filter dashboards"
                    value={filter()}
                    onInput={(e) => setFilter(e.currentTarget.value)}
                  />
                </div>
                <div class={css("cardGrid")}>
                  <For each={filteredDashboards()}>
                    {(dash) => (
                      <a
                        href={toHref(
                          profilerDashboardPath(dash.id),
                          org() === null ? undefined : { org: org() },
                        )}
                        class={[css("card"), css("cardLink")]}
                      >
                        <div class={css("row")}>
                          <strong>{dash.name}</strong>
                          <Show when={dash.builtin}>
                            <span class={css("badge")}>built-in</span>
                          </Show>
                        </div>
                        <div class="muted">{dash.description || "Saved fleet dashboard."}</div>
                      </a>
                    )}
                  </For>
                </div>
              </Show>
            </Match>

            <Match when={props.tab === "sessions"}>
              <Show
                when={signedIn()}
                fallback={
                  <p class="muted">
                    Sign in to view recorded sessions.{" "}
                    <a href={toHref(accountPath())} class="link-button">
                      Sign in
                    </a>
                  </p>
                }
              >
                <div class={css("row")}>
                  <div>
                    <h1 class={css("heading")}>Sessions</h1>
                    <p class="muted" style={{ margin: "2px 0 0" }}>
                      Saved fleet investigations and uploaded capture sessions.
                    </p>
                  </div>
                  <span class={css("grow")} />
                  <Show when={sessions.data()}>
                    {(data) => (
                      <span class="muted">
                        Pinned: {formatBytes(data().storage.pinnedBytes)} /{" "}
                        {formatBytes(data().storage.pinCapBytes)}
                      </span>
                    )}
                  </Show>
                  <input
                    type="search"
                    class="input"
                    aria-label="Filter sessions"
                    placeholder="Filter sessions"
                    value={filter()}
                    onInput={(e) => setFilter(e.currentTarget.value)}
                  />
                </div>
                <div class={css("tableBox")}>
                  <table>
                    <thead>
                      <tr>
                        <th>Name</th>
                        <th>Type</th>
                        <th>Updated</th>
                        <th aria-label="Actions" />
                      </tr>
                    </thead>
                    <tbody>
                      <For each={filteredSessions()}>
                        {(sess) => (
                          <tr>
                            <td>
                              <strong>
                                {sess.name ?? sess.capture?.name ?? `Session #${sess.id}`}
                              </strong>
                            </td>
                            <td>
                              <span class={[css("badge"), css("badgeAccent")]}>
                                {sess.captureId ? "Capture" : "Fleet"}
                              </span>
                            </td>
                            <td class="muted">{ago(sess.updatedAt, nowSec())}</td>
                            <td style={{ "text-align": "right" }}>
                              <a href={toHref(profilerSessionPath(sess.id))} class="button">
                                Open
                              </a>
                            </td>
                          </tr>
                        )}
                      </For>
                      <Show when={filteredSessions().length === 0}>
                        <tr>
                          <td colspan={4} class="muted">
                            No saved sessions yet. Open a dashboard to start one.
                          </td>
                        </tr>
                      </Show>
                    </tbody>
                  </table>
                </div>
              </Show>
            </Match>

            <Match when={props.tab === "captures"}>
              <div>
                <h1 class={css("heading")}>Captures (.usprof)</h1>
                <p class="muted" style={{ margin: "2px 0 0" }}>
                  Local recordings with sampled CPU stacks, instrumented Zones, and Kernel syscalls.
                </p>
              </div>
              <div class={css("tableBox")}>
                <table>
                  <thead>
                    <tr>
                      <th>File</th>
                      <th>Status</th>
                      <th aria-label="Actions" />
                    </tr>
                  </thead>
                  <tbody>
                    <For each={profiles()}>
                      {(prof) => (
                        <tr>
                          <td class="mono">
                            <strong>{fileName(prof.name)}</strong>
                          </td>
                          <td class="muted">{prof.recording ? "Recording…" : "Ready"}</td>
                          <td style={{ "text-align": "right" }}>
                            <a href={toHref(profilerCapturePath(prof.id))} class="button primary">
                              Inspect →
                            </a>
                          </td>
                        </tr>
                      )}
                    </For>
                    <Show when={profiles().length === 0}>
                      <tr>
                        <td colspan={3} class="muted">
                          No local profiles served by this microscope yet. Record one or start{" "}
                          <code>microscope web &lt;file.usprof&gt;</code>.
                        </td>
                      </tr>
                    </Show>
                  </tbody>
                </table>
              </div>
            </Match>

            <Match when={props.tab === "record"}>
              <div>
                <h1 class={css("heading")}>Record a profile</h1>
                <p class="muted" style={{ margin: "2px 0 0" }}>
                  Capture sampled CPU stacks, instrumented zones, and syscalls into a{" "}
                  <code>.usprof</code> file.
                </p>
              </div>
              <Show
                when={role() === "control"}
                fallback={
                  <div class={css("card")}>
                    <p class="muted" style={{ margin: "0" }}>
                      Connect to a local <code>microscope web</code> instance with control access to
                      record a profile.
                    </p>
                  </div>
                }
              >
                <div class={css("card")}>
                  <StartBody id={"record-page" as PaneId} pane={recordPane} />
                </div>
              </Show>
            </Match>
          </Switch>
        </div>
      </div>
    </div>
  );
}
