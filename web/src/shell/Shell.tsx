import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createMemo, createSignal, onSettled, Show } from "solid-js";

import { AREAS, areaOf, isWorkspace } from "../areas";
import { DENSITIES, setDensity, setTheme, THEMES } from "../prefs";
import { useRuntime } from "../runtime";
import { CommandPalette } from "../ui/CommandPalette";
import type { Command } from "../ui/commands";
import { EmptyState } from "../ui/States";
import { toast, ToastRegion } from "../ui/Toast";
import { type Account, signOut } from "./account";
import { pageCommands, workspaceMenus } from "./chrome";
import { Drawer } from "./Drawer";
import { TopBar, useVisibleAreas } from "./TopBar";

import styles from "./Shell.module.css";

export interface ShellProps {
  account: Account | null;
  onSignedOut: () => void;
  children?: JSX.Element;
}

const isPaletteKey = (event: KeyboardEvent) =>
  (event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === "k";

/** The chrome around every /app page: top bar, drawer, Ctrl+K palette, and toasts. */
export function Shell(props: ShellProps) {
  const runtime = useRuntime();
  const location = useLocation();
  const navigate = useNavigate();
  const areas = useVisibleAreas();
  const [palette, setPalette] = createSignal(false);
  const [drawer, setDrawer] = createSignal(false);

  const area = createMemo(() => areaOf(location.pathname));
  const workspace = createMemo(() => isWorkspace(location.pathname));
  const blocked = createMemo(() => runtime.mode === "local" && AREAS[area()].cloudOnly);

  const doSignOut = () => {
    signOut().then(
      () => {
        props.onSignedOut();
        return navigate("/app/login");
      },
      (error: unknown) => toast({ message: `Could not sign out: ${String(error)}`, tone: "err" }),
    );
  };

  const commands = createMemo((): Command[] => {
    const goTo = areas().map((each): Command => ({
      id: `go-${each}`,
      group: "Go to",
      title: AREAS[each].label,
      run: () => navigate(AREAS[each].href),
    }));
    const fromMenus = workspaceMenus().flatMap((menu) =>
      menu.items.flatMap((entry): Command[] =>
        entry.kind === "separator"
          ? []
          : [
              {
                id: `menu-${menu.label}-${entry.id}`,
                group: menu.label,
                title: entry.label,
                ...(entry.kind === "item" && entry.shortcut ? { shortcut: entry.shortcut } : {}),
                ...(entry.kind === "item" && entry.disabled ? { disabled: true } : {}),
                run: entry.run,
              },
            ],
      ),
    );
    const prefs: Command[] = [
      ...THEMES.map((each) => ({
        id: `theme-${each}`,
        group: "Theme",
        title: `Use ${each} theme`,
        keywords: "appearance color dark light",
        run: () => setTheme(each),
      })),
      ...DENSITIES.map((each) => ({
        id: `density-${each}`,
        group: "Density",
        title: `Use ${each} density`,
        keywords: "spacing size",
        run: () => setDensity(each),
      })),
    ];
    const account: Command[] =
      runtime.mode === "cloud" && props.account
        ? [
            {
              id: "account",
              group: "Go to",
              title: "Account",
              run: () => navigate("/app/account"),
            },
            {
              id: "orgs",
              group: "Go to",
              title: "Organizations",
              run: () => navigate("/app/orgs"),
            },
            { id: "sign-out", group: "Account", title: "Sign out", run: doSignOut },
          ]
        : [];
    return [...pageCommands(), ...fromMenus, ...goTo, ...account, ...prefs];
  });

  const onKey = (event: KeyboardEvent) => {
    if (isPaletteKey(event)) {
      event.preventDefault();
      setDrawer(false);
      setPalette((open) => !open);
    }
  };
  onSettled(() => {
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  return (
    <div class={styles.shell} data-area={area()} data-layout={workspace() ? "workspace" : "page"}>
      <a
        href="#main"
        class={styles.skip}
        onClick={(event) => {
          // The router handles fragment clicks itself and never moves focus, so move it here.
          event.preventDefault();
          document.querySelector<HTMLElement>("#main")?.focus();
        }}
      >
        Skip to content
      </a>
      <TopBar
        account={props.account}
        onSignOut={doSignOut}
        onOpenPalette={() => setPalette(true)}
        onOpenDrawer={() => setDrawer(true)}
      />
      <main id="main" tabindex="-1" class={workspace() ? styles.workspace : styles.page}>
        <Show
          when={!blocked()}
          fallback={
            <EmptyState title={`${AREAS[area()].label} needs Microscope cloud`}>
              <p>
                This page is part of microscope.dev. <code>microscope web</code> runs offline, so it
                only has the Debugger and Profiler.
              </p>
            </EmptyState>
          }
        >
          {props.children}
        </Show>
      </main>
      <Drawer
        open={drawer()}
        onClose={() => setDrawer(false)}
        account={props.account}
        onSignOut={doSignOut}
      />
      <CommandPalette open={palette()} onClose={() => setPalette(false)} commands={commands()} />
      <ToastRegion />
    </div>
  );
}
