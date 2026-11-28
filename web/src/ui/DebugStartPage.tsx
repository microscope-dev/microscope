import { useLocation, useNavigate } from "@solidjs/router";
import { createEffect, createMemo, Match, Show, Switch } from "solid-js";

import { KIND } from "../documents";
import { toHref } from "../history";
import { debugPath, debugSessionPath } from "../routes";
import { useModel } from "../store";
import { standalone } from "../target";
import { classOf } from "../workbench/classes";
import type { KindId, Pane, PaneId } from "../workbench/layout";
import { ConnectBody } from "./Account";
import { StartBody } from "./Picker";

import styles from "./pages.module.css";

const css = classOf(styles);

export type DebugStartTab = "launch" | "attach" | "core" | "connect";

function parseTab(search: string, connected: boolean): DebugStartTab {
  const raw = new URLSearchParams(search).get("tab");
  if (raw === "launch" || raw === "attach" || raw === "core" || raw === "connect") {
    return raw;
  }
  return connected ? "launch" : standalone ? "connect" : "launch";
}

const TAB_KIND: Record<Exclude<DebugStartTab, "connect">, KindId> = {
  launch: KIND.launch,
  attach: KIND.attach,
  core: KIND.core,
};

export function DebugIndexRedirect() {
  const navigate = useNavigate();
  const session = useModel((model) => model.state?.session ?? null);
  createEffect(
    () => session(),
    (id) => {
      navigate(toHref(id ? debugSessionPath(id) : debugPath("start")), { replace: true });
    },
  );
  return null;
}

export function DebugStartPage() {
  const location = useLocation();
  const navigate = useNavigate();
  const link = useModel((model) => model.link);
  const role = useModel((model) => model.hello?.role ?? null);
  const session = useModel((model) => model.state?.session ?? null);
  const connected = createMemo(() => link() === "open");
  const tab = createMemo(() => parseTab(location.search, connected()));

  const pickTab = (next: DebugStartTab) => {
    navigate(toHref(debugPath("start"), { tab: next }), { replace: true });
  };

  const paneFor = (t: Exclude<DebugStartTab, "connect">): Pane => ({
    kind: TAB_KIND[t],
    key: "",
    params: null,
  });

  return (
    <div class={css("main")} data-testid="debug-start-page">
      <div class={css("subbar")}>
        <button
          type="button"
          class={[css("subtab"), { [css("on")]: tab() === "launch" }]}
          aria-pressed={tab() === "launch" ? "true" : "false"}
          onClick={() => pickTab("launch")}
        >
          Launch program
        </button>
        <button
          type="button"
          class={[css("subtab"), { [css("on")]: tab() === "attach" }]}
          aria-pressed={tab() === "attach" ? "true" : "false"}
          onClick={() => pickTab("attach")}
        >
          Attach to process
        </button>
        <button
          type="button"
          class={[css("subtab"), { [css("on")]: tab() === "core" }]}
          aria-pressed={tab() === "core" ? "true" : "false"}
          onClick={() => pickTab("core")}
        >
          Open core dump
        </button>
        <Show when={standalone}>
          <button
            type="button"
            class={[css("subtab"), { [css("on")]: tab() === "connect" }]}
            aria-pressed={tab() === "connect" ? "true" : "false"}
            onClick={() => pickTab("connect")}
          >
            Connect via join link
          </button>
        </Show>
        <span class={css("grow")} />
        <Show when={session()}>
          {(id) => (
            <a href={toHref(debugSessionPath(id()))} class="button primary">
              Return to active session →
            </a>
          )}
        </Show>
      </div>

      <div class={css("pageScroll")}>
        <div class={css("pageInner")} style={{ "max-width": "780px" }}>
          <Switch>
            <Match when={tab() === "connect"}>
              <div>
                <h1 class={css("heading")}>Connect to a microscope</h1>
                <p class="muted" style={{ margin: "2px 0 0" }}>
                  Paste a join link printed by <code>microscope web</code> or created with Share.
                </p>
              </div>
              <div class={css("card")}>
                <ConnectBody />
              </div>
            </Match>
            <Match when={tab() !== "connect"}>
              <Show
                when={connected() && role() === "control"}
                fallback={
                  <div class={css("card")}>
                    <p class="muted" style={{ margin: "0" }}>
                      {connected()
                        ? "This link can only view the session."
                        : standalone
                          ? "Not connected to a microscope yet. Connect via a join link first."
                          : "Connecting to microscope…"}
                    </p>
                    <Show when={!connected() && standalone}>
                      <div class="actions">
                        <button
                          type="button"
                          class="button primary"
                          onClick={() => pickTab("connect")}
                        >
                          Connect via join link
                        </button>
                      </div>
                    </Show>
                  </div>
                }
              >
                <div class={css("card")}>
                  <StartBody
                    id={`debug-start-${tab()}` as PaneId}
                    pane={paneFor(tab() as Exclude<DebugStartTab, "connect">)}
                  />
                </div>
              </Show>
            </Match>
          </Switch>
        </div>
      </div>
    </div>
  );
}
