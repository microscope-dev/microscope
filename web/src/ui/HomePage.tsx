import { useNavigate } from "@solidjs/router";
import { createEffect, createMemo, For, Match, Show, Switch } from "solid-js";

import { checkAccount, useAccount } from "../account";
import { dashboardsApi } from "../dashboards";
import { ago, fleetApi } from "../fleet";
import { toHref } from "../history";
import { targetName } from "../model";
import { reload as reloadDirectory, useDirectory } from "../orgs";
import {
  debugPath,
  debugSessionPath,
  machinesPath,
  profilerCapturePath,
  profilerDashboardPath,
  profilerPath,
  profilerSessionPath,
} from "../routes";
import { useModel } from "../store";
import { standalone } from "../target";
import { classOf } from "../workbench/classes";
import { AccountBody, ConnectBody } from "./Account";
import { useLoaded } from "./Orgs";
import { fileName } from "./paths";

import styles from "./pages.module.css";

const css = classOf(styles);

export function HomePage() {
  const navigate = useNavigate();
  const state = useModel((model) => model.state);
  const link = useModel((model) => model.link);
  const session = useModel((model) => model.state?.session ?? null);
  const busy = useModel((model) => model.state?.busy ?? null);
  const profiles = useModel((model) => model.profiles);
  const account = useAccount();

  createEffect(
    () => [standalone, link(), state() !== null, session(), profiles().length, busy()] as const,
    ([isStandalone, currentLink, hasState, currentSession, profileCount, isBusy]) => {
      if (isStandalone) {
        return;
      }
      if (currentSession) {
        navigate(toHref(debugSessionPath(currentSession)), { replace: true });
        return;
      }
      const latest = !isBusy && profileCount > 0 ? profiles().at(-1) : undefined;
      if (latest) {
        navigate(toHref(profilerCapturePath(latest.id)), { replace: true });
        return;
      }
      if (hasState && !isBusy && currentLink === "open") {
        navigate(toHref(debugPath("start")), { replace: true });
      }
    },
  );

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

  return (
    <Show
      when={standalone}
      fallback={
        <div class={css("pageScroll")}>
          <div class="muted">{busy() ? `${busy()}…` : "Loading microscope…"}</div>
        </div>
      }
    >
      <Switch
        fallback={
          <div class={css("pageScroll")}>
            <div class="muted">Checking whether you are signed in…</div>
          </div>
        }
      >
        <Match when={account().kind === "in"}>
          <SignedInHome />
        </Match>
        <Match when={account().kind === "out" || account().kind === "unavailable"}>
          <SignedOutHome />
        </Match>
      </Switch>
    </Show>
  );
}

function SignedOutHome() {
  return (
    <div class={css("pageScroll")}>
      <div class={css("pageInner")}>
        <div class={css("cardGrid")}>
          <div class={css("card")}>
            <AccountBody />
          </div>
          <div class={css("card")}>
            <h2 class={css("subheading")}>Connect to a local microscope</h2>
            <ConnectBody />
          </div>
        </div>
      </div>
    </div>
  );
}

const nowSec = () => Math.floor(Date.now() / 1000);

function SignedInHome() {
  const account = useAccount();
  const directory = useDirectory();
  const session = useModel((model) => model.state?.session ?? null);
  const program = useModel((model) => targetName(model.state));
  const inferior = useModel((model) => model.state?.inferior.state ?? null);
  const profiles = useModel((model) => model.profiles);

  const username = createMemo(() => {
    const now = account();
    return now.kind === "in" ? now.user.username : "";
  });

  const orgs = createMemo(() => directory().orgs ?? []);
  const primaryOrg = createMemo(() => orgs()[0] ?? null);
  const primaryOrgId = createMemo(() => primaryOrg()?.id ?? null);

  const overview = useLoaded(
    () => fleetApi.overview(primaryOrgId(), "environment"),
    () => `home-fleet:${primaryOrgId()}`,
  );

  const dashboards = useLoaded(
    () => dashboardsApi.listDashboards(primaryOrgId()),
    () => `home-dash:${primaryOrgId()}`,
  );

  const sessions = useLoaded(
    () => dashboardsApi.listSessions(primaryOrgId()),
    () => `home-sess:${primaryOrgId()}`,
  );

  const ownerPrefix = createMemo(() =>
    orgs().length > 1 && primaryOrg() ? `${primaryOrg()?.name} / ` : "",
  );

  const totalLive = createMemo(() => overview.data()?.total.live ?? 0);
  const totalQuiet = createMemo(() => overview.data()?.total.quiet ?? 0);
  const totalGroups = createMemo(() => overview.data()?.groups.length ?? 0);

  return (
    <div class={css("pageScroll")} data-testid="home-page">
      <div class={css("pageInner")}>
        <div class={css("row")}>
          <div>
            <h1 class={css("heading")}>Welcome back, {username()}</h1>
            <p class="muted" style={{ margin: "2px 0 0" }}>
              Jump back into a session, dashboard, capture, or machine.
            </p>
          </div>
          <span class={css("grow")} />
          <a href={toHref(machinesPath("add"))} class="button">
            + Add machines
          </a>
          <a href={toHref(profilerPath("record"))} class="button primary">
            + Record profile
          </a>
        </div>

        <div class={css("cardGrid")}>
          <div class={css("statusCard")}>
            <div>
              <div class={css("row")}>
                <strong class={css("subheading")}>Debugger</strong>
                <Show when={session()}>
                  <span class={`pill ${inferior() === "running" ? "running" : "stopped"}`}>
                    {inferior() ?? "active"}
                  </span>
                </Show>
              </div>
              <div class="muted" style={{ "margin-top": "3px" }}>
                <Show when={session()} fallback="No active debug session.">
                  <span class="mono">{program() ?? session()}</span>
                </Show>
              </div>
            </div>
            <a
              href={toHref(session() ? debugSessionPath(session() ?? "") : debugPath("start"))}
              class={`button ${session() ? "primary" : ""}`}
            >
              {session() ? "Resume →" : "Start debugging →"}
            </a>
          </div>

          <div class={css("statusCard")}>
            <div>
              <div class={css("row")}>
                <strong class={css("subheading")}>Fleet</strong>
                <Show when={overview.data()}>
                  <span class={`pill ${totalLive() > 0 ? "running" : "idle"}`}>
                    {totalLive()} live
                  </span>
                </Show>
              </div>
              <div class="muted" style={{ "margin-top": "3px" }}>
                <Show when={overview.data()} fallback="Loading machine status…">
                  {totalLive() + totalQuiet() > 0
                    ? `${totalGroups()} ${totalGroups() === 1 ? "group" : "groups"}${totalQuiet() > 0 ? ` · ${totalQuiet()} quiet` : ""}`
                    : "No machines enrolled yet."}
                </Show>
              </div>
            </div>
            <a href={toHref(machinesPath())} class="button">
              {totalLive() + totalQuiet() > 0 ? "View machines →" : "Add machines →"}
            </a>
          </div>
        </div>

        <div class={css("row")}>
          <h2 class={css("subheading")}>Dashboards &amp; recent sessions</h2>
          <span class={css("grow")} />
          <a href={toHref(profilerPath())} class="link-button">
            All profiler views →
          </a>
        </div>

        <div class={css("tableBox")}>
          <table>
            <thead>
              <tr>
                <th>Name</th>
                <th>Kind</th>
                <th>Updated</th>
                <th aria-label="Actions" />
              </tr>
            </thead>
            <tbody>
              <For each={(dashboards.data()?.dashboards ?? []).slice(0, 4)}>
                {(dash) => (
                  <tr>
                    <td>
                      <Show when={ownerPrefix()}>
                        <span class={css("owner")}>{ownerPrefix()}</span>
                      </Show>
                      <strong>{dash.name}</strong>
                    </td>
                    <td>
                      <span class={css("badge")}>
                        {dash.builtin ? "Built-in dashboard" : "Dashboard"}
                      </span>
                    </td>
                    <td class="muted">
                      {dash.builtin || dash.updatedAt === null
                        ? "built-in"
                        : ago(dash.updatedAt, nowSec())}
                    </td>
                    <td style={{ "text-align": "right" }}>
                      <a
                        href={toHref(
                          profilerDashboardPath(dash.id),
                          primaryOrgId() === null ? undefined : { org: primaryOrgId() },
                        )}
                        class="button"
                      >
                        Open
                      </a>
                    </td>
                  </tr>
                )}
              </For>
              <For each={(sessions.data()?.sessions ?? []).slice(0, 5)}>
                {(sess) => (
                  <tr>
                    <td>
                      <Show when={ownerPrefix()}>
                        <span class={css("owner")}>{ownerPrefix()}</span>
                      </Show>
                      <strong>{sess.name ?? sess.capture?.name ?? `Session #${sess.id}`}</strong>
                    </td>
                    <td>
                      <span class={[css("badge"), css("badgeAccent")]}>
                        {sess.captureId ? "Capture session" : "Fleet session"}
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
              <For each={profiles()}>
                {(prof) => (
                  <tr>
                    <td>
                      <strong>{fileName(prof.name)}</strong>
                    </td>
                    <td>
                      <span class={css("badge")}>Local capture</span>
                    </td>
                    <td class="muted">{prof.recording ? "recording" : "local"}</td>
                    <td style={{ "text-align": "right" }}>
                      <a href={toHref(profilerCapturePath(prof.id))} class="button">
                        Open
                      </a>
                    </td>
                  </tr>
                )}
              </For>
              <Show
                when={
                  (dashboards.data()?.dashboards.length ?? 0) === 0 &&
                  (sessions.data()?.sessions.length ?? 0) === 0 &&
                  profiles().length === 0
                }
              >
                <tr>
                  <td colspan={4} class="muted">
                    No dashboards, sessions, or captures yet.
                  </td>
                </tr>
              </Show>
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}
