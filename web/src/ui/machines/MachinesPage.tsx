import { useLocation, useNavigate } from "@solidjs/router";
import { createEffect, createMemo, createSignal, For, onSettled, Show, untrack } from "solid-js";

import { checkAccount, useAccount } from "../../account";
import {
  fleetApi,
  HOME,
  type Look,
  machinesWindow,
  setLook,
  useMachinesWindow,
  type View,
} from "../../fleet";
import { toHref } from "../../history";
import { reload as reloadDirectory, useDirectory } from "../../orgs";
import { accountPath, machinesPath } from "../../routes";
import { classOf } from "../../workbench/classes";
import { isTextBox } from "../../workbench/keys";
import { useLoaded } from "../Orgs";
import { AddView } from "./Add";
import { KeysView } from "./Keys";
import { ListView, Retry } from "./List";
import { OverviewView } from "./Overview";
import { OwnerButton, useNow } from "./parts";

import styles from "../pages.module.css";

const css = classOf(styles);

const SEARCH_DELAY_MS = 250;
const OVERVIEW_EVERY_MS = 60_000;

interface FieldRef {
  current: HTMLInputElement | undefined;
}

const tabOf = (v: View): View => (v === "add" ? "overview" : v === "newkey" ? "keys" : v);

function viewToSubpath(view: View): string {
  switch (view) {
    case "list":
      return "list";
    case "keys":
      return "keys";
    case "add":
      return "add";
    case "newkey":
      return "keys/new";
    default:
      return "";
  }
}

function summary(live: number, groups: number, computedAt: number, now: number): string {
  const secs = Math.max(0, Math.round(now - computedAt));
  const updated =
    secs < 10 ? "just now" : secs < 120 ? `${secs} s ago` : `${Math.round(secs / 60)} min ago`;
  return `${live.toLocaleString("en-US")} live in ${groups} ${groups === 1 ? "group" : "groups"} · updated ${updated}`;
}

function Search(props: { look: Look; field: FieldRef }) {
  const initialQ = untrack(() => props.look.q);
  const [text, setText] = createSignal(initialQ);
  let shown = initialQ;

  createEffect(
    () => props.look.q,
    (q) => {
      if (q !== shown) {
        shown = q;
        setText(q);
      }
    },
  );

  const pending = createMemo(() => ({ text: text(), q: props.look.q, view: props.look.view }), {
    equals: (a, b) => a.text === b.text && a.q === b.q && a.view === b.view,
  });

  createEffect(
    () => pending(),
    ({ text: currentText, q, view }) => {
      if (currentText === q) {
        return;
      }
      const typedOver = machinesWindow.getState().look.machine;
      const timer = setTimeout(() => {
        shown = currentText;
        const picked = machinesWindow.getState().look.machine !== typedOver;
        setLook({
          q: currentText,
          ...(picked ? {} : { machine: null }),
          ...(view === "list" ? {} : { view: "list" }),
        });
      }, SEARCH_DELAY_MS);
      return () => clearTimeout(timer);
    },
  );

  onSettled(() => () => {
    props.field.current = undefined;
  });

  return (
    <input
      ref={(node) => {
        props.field.current = node;
      }}
      class="input machines-search"
      type="search"
      aria-label="Find a machine"
      placeholder="Find a machine by hostname, IP, MAC, or instance id"
      value={text()}
      onInput={(event) => setText(event.currentTarget.value)}
    />
  );
}

export function MachinesPage(props: { view: View }) {
  const navigate = useNavigate();
  const location = useLocation();
  const now = useAccount();
  const directory = useDirectory();
  const look = useMachinesWindow((w) => w.look);
  const field: FieldRef = { current: undefined };

  createEffect(
    () => now().kind,
    (kind) => {
      if (kind === "checking") {
        void checkAccount();
      }
      if (kind === "in") {
        void reloadDirectory();
      }
    },
  );

  // Sync route view + optional ?machine= query param into shared machines look state.
  createEffect(
    () => [props.view, location.search] as const,
    ([routeView, search]) => {
      const params = new URLSearchParams(search);
      const machineRaw = params.get("machine");
      const machine = machineRaw && /^\d+$/u.test(machineRaw) ? Number(machineRaw) : undefined;
      const current = machinesWindow.getState().look;
      if (current.view !== routeView || (machine !== undefined && current.machine !== machine)) {
        setLook({
          view: routeView,
          ...(machine === undefined ? {} : { machine }),
        });
      }
    },
  );

  // When inner views (OverviewView, AddView, KeysView) call setLook({ view: ... }), mirror to URL.
  createEffect(
    () => look().view,
    (nextView) => {
      if (nextView !== props.view) {
        navigate(toHref(machinesPath(viewToSubpath(nextView))));
      }
    },
  );

  const onKeyDown = (event: KeyboardEvent) => {
    if (event.key === "/" && !isTextBox(document.activeElement)) {
      event.preventDefault();
      if (field.current) {
        field.current.focus();
      } else {
        navigate(toHref(machinesPath("list")));
      }
    }
  };

  onSettled(() => {
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  });

  const orgs = createMemo(() => directory().orgs ?? []);

  return (
    <div class={css("main")} data-testid="machines-page">
      <Show
        when={now().kind === "in"}
        fallback={
          <div class={css("pageScroll")}>
            <Show
              when={now().kind === "checking"}
              fallback={
                <div class={css("pageInner")}>
                  <h1 class={css("heading")}>Machines</h1>
                  <p class="muted">
                    Sign in to view and enroll machines.{" "}
                    <a href={toHref(accountPath())} class="link-button">
                      Sign in
                    </a>
                  </p>
                </div>
              }
            >
              <p class="muted">Checking whether you are signed in…</p>
            </Show>
          </div>
        }
      >
        <MachinesContent
          look={look()}
          tab={tabOf(look().view)}
          orgs={orgs()}
          field={field}
          onPickView={(view) => {
            setLook({ view, machine: null });
            navigate(toHref(machinesPath(viewToSubpath(view))));
          }}
        />
      </Show>
    </div>
  );
}

function MachinesContent(props: {
  look: Look;
  tab: View;
  orgs: readonly { id: number; name: string }[];
  field: FieldRef;
  onPickView: (view: View) => void;
}) {
  const now = useNow(5_000);
  const overview = useLoaded(
    () => fleetApi.overview(props.look.org, props.look.split),
    () => `${props.look.org}:${props.look.split}`,
    () => String(props.look.org),
  );
  const keysWanted = createMemo(
    () =>
      props.look.view === "keys" ||
      props.look.view === "add" ||
      props.look.view === "newkey" ||
      props.look.view === "list",
  );
  const keys = useLoaded(
    () => (keysWanted() ? fleetApi.keys(props.look.org) : Promise.resolve(null)),
    () => `${props.look.org}:${keysWanted()}`,
  );

  onSettled(() => {
    const timer = setInterval(overview.again, OVERVIEW_EVERY_MS);
    return () => clearInterval(timer);
  });

  const changed = () => {
    overview.again();
    keys.again();
  };

  const adding = createMemo(() => props.look.view === "add" || props.look.view === "newkey");
  const owner = createMemo(() => overview.data()?.role === "owner");

  return (
    <>
      <div class={css("subbar")}>
        <a
          href={toHref(machinesPath())}
          class={[css("subtab"), { [css("on")]: props.tab === "overview" && !adding() }]}
          aria-current={props.tab === "overview" && !adding() ? "page" : undefined}
        >
          Overview
        </a>
        <a
          href={toHref(machinesPath("list"))}
          class={[css("subtab"), { [css("on")]: props.tab === "list" }]}
          aria-current={props.tab === "list" ? "page" : undefined}
        >
          Inventory
        </a>
        <a
          href={toHref(machinesPath("keys"))}
          class={[css("subtab"), { [css("on")]: props.tab === "keys" }]}
          aria-current={props.tab === "keys" ? "page" : undefined}
        >
          Enrollment keys
        </a>
        <span class={css("grow")} />
        <Show when={props.orgs.length > 0}>
          <select
            class="input compact"
            aria-label="Owner filter"
            value={props.look.org ?? ""}
            onChange={(event) =>
              setLook({
                ...HOME,
                view:
                  props.look.view === "newkey" || props.look.view === "add"
                    ? props.look.view
                    : props.look.view,
                org: event.currentTarget.value === "" ? null : Number(event.currentTarget.value),
              })
            }
          >
            <option value="">Personal</option>
            <For each={props.orgs}>{(o) => <option value={o.id}>{o.name}</option>}</For>
          </select>
        </Show>
        <Show when={overview.data()}>
          {(data) => (
            <span class="muted" style={{ "font-size": "12px", "margin-inline": "8px" }}>
              {summary(data().total.live, data().groups.length, data().computed_at, now())}
            </span>
          )}
        </Show>
        <Show
          when={props.look.view === "keys"}
          fallback={
            <OwnerButton owner={owner()} onClick={() => props.onPickView("add")}>
              + Add machines
            </OwnerButton>
          }
        >
          <OwnerButton owner={owner()} onClick={() => props.onPickView("newkey")}>
            + New key
          </OwnerButton>
        </Show>
      </div>

      <div class={css("pageScroll")}>
        <Show
          when={overview.data()}
          fallback={<Retry error={overview.error()} again={overview.again} />}
        >
          {(data) => (
            <div style={{ display: "flex", "flex-direction": "column", gap: "12px" }}>
              <Show when={adding()}>
                <div>
                  <button
                    type="button"
                    class="link-button"
                    onClick={() =>
                      props.onPickView(props.look.view === "newkey" ? "keys" : "overview")
                    }
                  >
                    ←{" "}
                    {props.look.view === "newkey" ? "Back to enrollment keys" : "Back to machines"}
                  </button>
                </div>
              </Show>

              <Show when={props.look.view === "list"}>
                <div class="machines-find">
                  <Search look={props.look} field={props.field} />
                </div>
              </Show>

              <div>
                <Show when={props.look.view === "overview"}>
                  <Show
                    when={
                      data().total.live +
                        data().total.quiet +
                        data().total.stopped +
                        data().total.revoked >
                      0
                    }
                    fallback={
                      <div class={css("pageInner")}>
                        <div class={css("card")}>
                          <h2 class={css("subheading")}>No machines enrolled yet</h2>
                          <p class="muted" style={{ margin: "0" }}>
                            Install the Microscope agent on a host or cluster to stream continuous
                            profiles and system telemetry.
                          </p>
                          <div class="actions">
                            <OwnerButton owner={owner()} onClick={() => props.onPickView("add")}>
                              + Add machines
                            </OwnerButton>
                          </div>
                        </div>
                      </div>
                    }
                  >
                    <OverviewView overview={data()} />
                  </Show>
                </Show>
                <Show when={props.look.view === "list"}>
                  <ListView
                    look={props.look}
                    overview={data()}
                    keys={keys.data()}
                    now={now()}
                    changed={changed}
                  />
                </Show>
                <Show when={props.look.view === "keys"}>
                  <Show
                    when={keys.data()}
                    fallback={
                      <Retry error={keys.error()} again={keys.again} what="enrollment keys" />
                    }
                  >
                    {(keyList) => (
                      <KeysView keys={keyList()} owner={owner()} now={now()} changed={changed} />
                    )}
                  </Show>
                </Show>
                <Show when={adding()}>
                  <Show
                    when={keys.data()}
                    fallback={
                      <Retry error={keys.error()} again={keys.again} what="enrollment keys" />
                    }
                  >
                    {(keyList) => (
                      <Show when={`${props.look.view}:${props.look.org}`} keyed>
                        <AddView
                          overview={data()}
                          keys={keyList()}
                          install={props.look.view === "add"}
                          changed={changed}
                        />
                      </Show>
                    )}
                  </Show>
                </Show>
              </div>
            </div>
          )}
        </Show>
      </div>
    </>
  );
}
