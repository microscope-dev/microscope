import { useLocation } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createMemo, createSignal, Show } from "solid-js";

import { useAccount } from "../account";
import { base, withinBase } from "../base";
import { toHref } from "../history";
import { targetName } from "../model";
import {
  accountPath,
  appPath,
  debugPath,
  debugSessionPath,
  machinesPath,
  orgsPath,
  profilerPath,
  routeArea,
} from "../routes";
import { isBoolean, read, write } from "../storage";
import { useModel } from "../store";
import { standalone } from "../target";
import { classOf } from "../workbench/classes";

import styles from "./AppRail.module.css";

const css = classOf(styles);

const RAIL_KEY = "microscope-rail-collapsed";

function RailIcon(props: { children: JSX.Element }) {
  return (
    <svg
      class={css("icon")}
      width="15"
      height="15"
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      stroke-width="1.4"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      {props.children}
    </svg>
  );
}

const HomeIcon = () => (
  <RailIcon>
    <path d="M2.5 7.5 8 2.5l5.5 5" />
    <path d="M4 6.5V13.5h8V6.5" />
  </RailIcon>
);

const DebugIcon = () => (
  <RailIcon>
    <circle cx="8" cy="8" r="3.2" />
    <path d="M8 2v2M8 12v2M2 8h2M12 8h2" />
  </RailIcon>
);

const ProfilerIcon = () => (
  <RailIcon>
    <path d="M2.5 13V9.5M6 13V6M9.5 13V8M13 13V3.5" />
  </RailIcon>
);

const MachinesIcon = () => (
  <RailIcon>
    <rect x="2.5" y="2.5" width="11" height="4.5" rx="1" />
    <rect x="2.5" y="9" width="11" height="4.5" rx="1" />
    <circle cx="5" cy="4.75" r="0.6" fill="currentColor" />
    <circle cx="5" cy="11.25" r="0.6" fill="currentColor" />
  </RailIcon>
);

const OrgsIcon = () => (
  <RailIcon>
    <circle cx="6" cy="5.5" r="2.2" />
    <path d="M2.2 13c.4-2.1 1.9-3.2 3.8-3.2s3.4 1.1 3.8 3.2" />
    <circle cx="11.5" cy="6.2" r="1.6" />
    <path d="M10.5 10c1.4.2 2.7 1.1 3.1 3" />
  </RailIcon>
);

const PrefsIcon = () => (
  <RailIcon>
    <path d="M2.5 4.5h11M2.5 8h11M2.5 11.5h11" />
    <circle cx="5.5" cy="4.5" r="1.3" fill="var(--surface)" />
    <circle cx="10.5" cy="8" r="1.3" fill="var(--surface)" />
    <circle cx="7" cy="11.5" r="1.3" fill="var(--surface)" />
  </RailIcon>
);

export function AppRail() {
  const [collapsed, setCollapsed] = createSignal(read(RAIL_KEY, false, isBoolean));
  const location = useLocation();
  const pathname = createMemo(() => withinBase(location.pathname));
  const area = createMemo(() => routeArea(pathname()));
  const account = useAccount();
  const session = useModel((model) => model.state?.session ?? null);
  const inferior = useModel((model) => model.state?.inferior.state ?? null);
  const program = useModel((model) => targetName(model.state));

  const toggle = () => {
    const next = !collapsed();
    setCollapsed(next);
    write(RAIL_KEY, next);
  };

  const debugHref = createMemo(() => {
    const id = session();
    return toHref(id ? debugSessionPath(id) : debugPath());
  });

  const debugTooltip = createMemo(() => {
    const name = program();
    const state = inferior();
    return name ? `Debugger (${name}${state ? ` · ${state}` : ""})` : "Debugger";
  });

  const user = createMemo(() => {
    const now = account();
    return now.kind === "in" ? now.user : null;
  });

  const initial = createMemo(() => {
    const current = user();
    return current ? (current.username[0] ?? "U") : "?";
  });

  return (
    <aside
      class={[css("rail"), { [css("collapsed")]: collapsed() }]}
      aria-label="Application navigation"
      data-testid="app-rail"
      data-collapsed={collapsed() ? "true" : "false"}
    >
      <div class={css("top")}>
        <a
          href={toHref(standalone ? appPath() : debugPath())}
          class={css("brand")}
          aria-label="microscope home"
          title="microscope"
        >
          <img src={`${base}favicon.svg`} alt="" />
          <Show when={!collapsed()}>
            <span>microscope</span>
          </Show>
        </a>
        <button
          type="button"
          class={css("toggle")}
          aria-label={collapsed() ? "Expand sidebar" : "Collapse sidebar"}
          aria-expanded={collapsed() ? "false" : "true"}
          title={collapsed() ? "Expand sidebar" : "Collapse sidebar"}
          data-testid="rail-toggle"
          onClick={toggle}
        >
          {collapsed() ? "»" : "«"}
        </button>
      </div>

      <nav class={css("nav")} aria-label="Primary">
        <Show when={standalone}>
          <a
            href={toHref(appPath())}
            class={[css("item"), { [css("on")]: area() === "home" }]}
            aria-current={area() === "home" ? "page" : undefined}
            title="Home"
            data-testid="nav-home"
          >
            <HomeIcon />
            <Show when={!collapsed()}>
              <span>Home</span>
            </Show>
          </a>
        </Show>

        <a
          href={debugHref()}
          class={[css("item"), { [css("on")]: area() === "debugger" }]}
          aria-current={area() === "debugger" ? "page" : undefined}
          title={debugTooltip()}
          data-testid="nav-debugger"
        >
          <DebugIcon />
          <Show when={!collapsed()}>
            <span>Debugger</span>
          </Show>
          <Show when={session()}>
            <span
              class={[css("live"), { [css("running")]: inferior() === "running" }]}
              title={debugTooltip()}
            />
          </Show>
        </a>

        <a
          href={toHref(profilerPath())}
          class={[css("item"), { [css("on")]: area() === "profiler" }]}
          aria-current={area() === "profiler" ? "page" : undefined}
          title="Profiler"
          data-testid="nav-profiler"
        >
          <ProfilerIcon />
          <Show when={!collapsed()}>
            <span>Profiler</span>
          </Show>
        </a>

        <Show when={standalone}>
          <a
            href={toHref(machinesPath())}
            class={[css("item"), { [css("on")]: area() === "machines" }]}
            aria-current={area() === "machines" ? "page" : undefined}
            title="Machines"
            data-testid="nav-machines"
          >
            <MachinesIcon />
            <Show when={!collapsed()}>
              <span>Machines</span>
            </Show>
          </a>
        </Show>
      </nav>

      <div class={css("foot")}>
        <Show
          when={standalone}
          fallback={
            <a
              href={toHref(accountPath("preferences"))}
              class={[css("item"), { [css("on")]: area() === "account" }]}
              aria-current={area() === "account" ? "page" : undefined}
              title="Preferences"
              data-testid="nav-preferences"
            >
              <PrefsIcon />
              <Show when={!collapsed()}>
                <span>Preferences</span>
              </Show>
            </a>
          }
        >
          <a
            href={toHref(orgsPath())}
            class={[css("item"), { [css("on")]: area() === "orgs" }]}
            aria-current={area() === "orgs" ? "page" : undefined}
            title="Organizations"
            data-testid="nav-orgs"
          >
            <OrgsIcon />
            <Show when={!collapsed()}>
              <span>Organizations</span>
            </Show>
          </a>

          <a
            href={toHref(accountPath())}
            class={[css("user"), { [css("on")]: area() === "account" }]}
            aria-current={area() === "account" ? "page" : undefined}
            title={user() ? `${user()?.username} · Account & preferences` : "Sign in"}
            data-testid="nav-account"
          >
            <span class={css("avatar")} aria-hidden="true">
              {initial()}
            </span>
            <Show when={!collapsed()}>
              <div class={css("userMeta")}>
                <div class={css("userName")}>{user() ? user()?.username : "Sign in"}</div>
                <div class={css("userSub")}>
                  {user() ? "Account & prefs" : "Connect or sign in"}
                </div>
              </div>
            </Show>
          </a>
        </Show>
      </div>
    </aside>
  );
}
