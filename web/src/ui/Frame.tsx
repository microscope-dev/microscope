import { useLocation } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createEffect, createMemo, onSettled, Show } from "solid-js";

import { withinBase } from "../base";
import { dashboardsWindow } from "../dashboards";
import { commandName } from "../model";
import { useModel } from "../store";
import { flash } from "../tab";
import { classOf } from "../workbench/classes";
import { isTextBox, keepsEscape } from "../workbench/keys";
import { AppRail } from "./AppRail";
import { COMMANDS, useCommands } from "./commands";
import { SaveDashboardModal } from "./dashboards/SaveDashboardModal";

import styles from "./pages.module.css";

const css = classOf(styles);

const JOINING = { "grid-template-rows": "1fr" };

export function Frame(props: { children?: JSX.Element }) {
  const name = useModel((model) => commandName(model.state));
  const inferior = useModel((model) => model.state?.inferior.state);
  const location = useLocation();
  useKeys();

  createEffect(
    () => [name(), inferior()] as const,
    ([currentName, currentInferior]) => {
      const state =
        currentInferior === "stopped"
          ? "stopped"
          : currentInferior === "running"
            ? "running"
            : null;
      document.title = currentName
        ? `${currentName}${state ? ` · ${state}` : ""} · microscope`
        : "microscope";
    },
  );

  const joining = createMemo(() => {
    const path = withinBase(location.pathname);
    return path === "/app/join" || path === "/join";
  });

  return (
    <Show
      when={!joining()}
      fallback={
        <div class="app" style={JOINING}>
          {props.children}
        </div>
      }
    >
      <div class={css("shell")}>
        <AppRail />
        <div class={css("main")}>{props.children}</div>
        <SaveDashboardModal />
      </div>
    </Show>
  );
}

/**
 * Global capture-phase keydown handler so workbench/debugger shortcuts win over pane handlers
 * and browser defaults, while standing down when modal dialogs are open or an element owns Escape.
 */
function useKeys() {
  const { run } = useCommands();
  const listener = (event: KeyboardEvent) => {
    if (
      event.isComposing ||
      dashboardsWindow.getState().saveDialogOpen ||
      (event.key === "Escape" && keepsEscape(document.activeElement))
    ) {
      return;
    }
    const typing = isTextBox(document.activeElement);
    const command = COMMANDS.match(event, typing);
    if (command === null) {
      if (typing && event.key === "Escape" && document.activeElement instanceof HTMLElement) {
        const box = document.activeElement;
        setTimeout(() => box.blur(), 0);
      }
      return;
    }
    const ran = run(command);
    if (ran.state === "blocked") {
      flash(ran.why);
    }

    if (ran.state !== "absent" || /^F\d+$/u.test(event.key)) {
      event.preventDefault();
    }
  };
  onSettled(() => {
    window.addEventListener("keydown", listener, { capture: true });
    return () => window.removeEventListener("keydown", listener, { capture: true });
  });
}
