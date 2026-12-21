import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import {
  createEffect,
  createMemo,
  createSignal,
  Errored,
  Loading,
  onSettled,
  Show,
} from "solid-js";

import { savePreferences } from "../account/api";
import { createWatcher, WatcherContext } from "../dashboards/packages/watch";
import { sectionNames, sections } from "../home/sections";
import { NotFound } from "../pages/Placeholder";
import { DENSITIES, setDensity, setTheme, THEMES } from "../prefs";
import { useProducts } from "../product";
import { useRuntime } from "../runtime";
import { CommandPalette } from "../ui/CommandPalette";
import type { Command } from "../ui/commands";
import { ErrorState, LoadingState } from "../ui/States";
import { ToastRegion } from "../ui/Toast";
import { recordVisit, visitKey } from "../visits";
import type { Account } from "./account";
import { pageCommands, workspaceMenus } from "./chrome";
import { destinations } from "./destinations";
import { Drawer } from "./Drawer";
import { SignOutDialog } from "./SignOutDialog";
import { TopBar, useArea, useNavProducts } from "./TopBar";

import styles from "./Shell.module.css";

export interface ShellProps {
  account: Account | null;
  onSignedOut: () => void;
  children?: JSX.Element;
}

/**
 * Whether a render error is the browser failing to fetch the page's code or styles: a dynamic
 * import (Chromium, Firefox, and Safari word it differently) or Vite's CSS preload.
 */
export function isLoadFailure(error: unknown): boolean {
  return (
    error instanceof Error &&
    /dynamically imported module|Importing a module script failed|Unable to preload CSS/u.test(
      error.message,
    )
  );
}

/** Why a page could not show: its code did not load, or it hit a bug, which is logged. */
function PageFailure(props: { error: unknown }) {
  createEffect(
    () => props.error,
    (error) => {
      if (!isLoadFailure(error)) {
        // oxlint-disable-next-line no-console -- a render bug must reach the console
        console.error(error);
      }
    },
  );
  return (
    <Show
      when={isLoadFailure(props.error)}
      fallback={
        <ErrorState
          title="This page stopped working"
          error="Something went wrong while showing it. Reload to try again."
          onRetry={() => window.location.reload()}
        />
      }
    >
      <ErrorState
        title="This page did not load"
        error="Check the connection to the server, then try again."
        onRetry={() => window.location.reload()}
      />
    </Show>
  );
}

/** How long a page has to stay open to count as a visit, so passing through it does not. */
export const VISIT_DWELL_MS = 1000;

/** Records the cloud pages someone stays on, for Home's Recently visited. */
function useRecordVisits(signedIn: () => boolean) {
  const runtime = useRuntime();
  const location = useLocation();
  const products = useProducts();
  let last = "";
  createEffect(
    () =>
      runtime.mode === "cloud" && signedIn()
        ? products.visit(location.pathname, location.search)
        : null,
    (visit) => {
      const key = visitKey(visit);
      if (visit === null || key === last) {
        return;
      }
      const timer = setTimeout(() => {
        last = key;
        recordVisit(visit);
      }, VISIT_DWELL_MS);
      return () => clearTimeout(timer);
    },
  );
}

const isPaletteKey = (event: KeyboardEvent) =>
  (event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === "k";

const aliases = {
  Recent: "home history visited",
  Dashboards: "boards charts panels templates",
  Visualizers: "gallery charts renderers examples",
  Investigations: "sessions pinned saved views incidents",
  Captures: "profiles recordings uploads usprof",
  Machines: "hosts servers computers agents fleet nodes",
  Projects: "services collection routing symbols",
};

/** The chrome around every /app page: top bar, drawer, Ctrl+K palette, and toasts. */
export function Shell(props: ShellProps) {
  const runtime = useRuntime();
  const location = useLocation();
  const navigate = useNavigate();
  const products = useProducts();
  const nav = useNavProducts();
  const [palette, setPalette] = createSignal(false);
  const [drawer, setDrawer] = createSignal(false);
  const [signingOut, setSigningOut] = createSignal(false);

  const area = useArea();
  const watcher = createWatcher(
    () => runtime.mode === "local" && ["dashboards", "visualizers"].includes(area().id),
    () => props.account?.username,
  );
  // A real page that this mode hides, such as Machines under `microscope web`.
  const hidden = createMemo(() => products.hides(location.pathname, runtime.mode));
  const workspace = createMemo(() => !hidden() && products.isWorkspace(location.pathname));

  const requestSignOut = () => setSigningOut(true);
  useRecordVisits(() => props.account !== null);

  const commands = createMemo((): Command[] => {
    const goTo: Command[] = [
      ...(runtime.mode === "cloud"
        ? sectionNames.map((title) => ({
            id: `section-${title}`,
            group: "Go to",
            title,
            keywords: aliases[title],
            run: () => navigate(sections[title]),
          }))
        : []),
      ...nav().map((each): Command => ({
        id: `go-${each.id}`,
        group: "Go to",
        title: each.label,
        run: () => navigate(each.base),
      })),
    ];
    const fromMenus = workspaceMenus().flatMap((menu) =>
      menu.items.flatMap((entry): Command[] =>
        entry.kind === "separator"
          ? []
          : [
              {
                id: `menu-${menu.label}-${entry.id}`,
                group: menu.label,
                title: entry.label,
                ...(entry.kind !== "radio" && entry.shortcut ? { shortcut: entry.shortcut } : {}),
                ...(entry.kind === "item" && entry.disabled ? { disabled: true } : {}),
                run: entry.kind === "link" ? () => navigate(entry.href) : entry.run,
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
        run: () => {
          setTheme(each);
          if (runtime.mode === "cloud" && props.account) {
            void savePreferences({ theme: each }).catch(() => {});
          }
        },
      })),
      ...DENSITIES.map((each) => ({
        id: `density-${each}`,
        group: "Density",
        title: `Use ${each} density`,
        keywords: "spacing size",
        run: () => {
          setDensity(each);
          if (runtime.mode === "cloud" && props.account) {
            void savePreferences({ density: each }).catch(() => {});
          }
        },
      })),
    ];
    const account: Command[] =
      runtime.mode === "cloud" && props.account
        ? [
            {
              id: "account",
              group: "Go to",
              title: "Account",
              keywords: "profile settings preferences",
              run: () => navigate("/app/account"),
            },
            {
              id: "orgs",
              group: "Go to",
              title: "Organizations",
              keywords: "teams orgs membership workspaces",
              run: () => navigate("/app/orgs"),
            },
            { id: "sign-out", group: "Account", title: "Sign out", run: requestSignOut },
            ...destinations(navigate, props.account.superAdmin),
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
    <div
      class={styles.shell}
      data-area={area().id}
      data-layout={workspace() ? "workspace" : "page"}
    >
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
        onSignOut={requestSignOut}
        onOpenPalette={() => setPalette(true)}
        onOpenDrawer={() => setDrawer(true)}
      />
      <main id="main" tabindex="-1" class={workspace() ? styles.workspace : styles.page}>
        <Show when={!hidden()} fallback={<NotFound />}>
          {/* A page whose code failed to load, such as when the server went away, says so
              instead of spinning. Anything else is a bug, so it goes to the console too. */}
          <Errored fallback={(error) => <PageFailure error={error()} />}>
            <WatcherContext value={watcher}>
              <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
            </WatcherContext>
          </Errored>
        </Show>
      </main>
      <Drawer
        open={drawer()}
        onClose={() => setDrawer(false)}
        account={props.account}
        onSignOut={requestSignOut}
      />
      <SignOutDialog
        open={signingOut()}
        onClose={() => setSigningOut(false)}
        onSignedOut={props.onSignedOut}
      />
      <CommandPalette
        open={palette()}
        onClose={() => setPalette(false)}
        commands={commands()}
        cloud={runtime.mode === "cloud" && props.account ? navigate : undefined}
      />
      <ToastRegion />
    </div>
  );
}
