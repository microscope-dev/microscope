import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import {
  createEffect,
  createMemo,
  createSignal,
  Errored,
  lazy,
  Loading,
  onSettled,
  Show,
} from "solid-js";

import { savePreferences } from "../account/preferencesApi";
import { CODE_FONTS, THEMES, UI_FONTS } from "../appearance/library";
import { createWatcher, WatcherContext } from "../dashboards/packages/watch";
import { sectionNames, sections } from "../home/sections";
import { NotFound } from "../pages/Placeholder";
import { DENSITIES, MODES, type Prefs, setPrefs } from "../prefs";
import { useProducts } from "../product";
import { useRuntime } from "../runtime";
import { CommandPalette } from "../ui/CommandPalette";
import type { Command } from "../ui/commands";
import { Dialog } from "../ui/Dialog";
import type { MenuEntry } from "../ui/Menu";
import { ErrorState, LoadingState } from "../ui/States";
import { ToastRegion } from "../ui/Toast";
import { useFormFactor } from "../ui/viewport";
import { recordVisit, visitKey } from "../visits";
import type { Account } from "./account";
import { destinations } from "./destinations";
import { folded, isFoldKey, setFolded } from "./fold";
import { pageCommands } from "./pageCommands";
import { type AccountActions, type Fold, SheetContents, Sidebar, Strip } from "./Sidebar";
import { SignOutDialog } from "./SignOutDialog";
import { WorkspaceNavigation } from "./WorkspaceMenus";

import styles from "./Shell.module.css";

const Appearance = lazy(async () => ({
  default: (await import("../appearance/Appearance")).Appearance,
}));

export interface ShellProps {
  /** The signed-in account, null when nobody is, and undefined until services has answered. */
  account: Account | null | undefined;
  onSignedOut: () => void;
  children?: JSX.Element;
}

/**
 * Whether a render error is the browser failing to fetch the page's code or styles: a dynamic
 * import (Chromium, Firefox, and Safari word it differently) or Vite's CSS preload.
 */
function isLoadFailure(error: unknown): boolean {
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
const VISIT_DWELL_MS = 1000;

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

/** The chrome around every /app page: the sidebar, Ctrl+K palette, and toasts. */
export function Shell(props: ShellProps) {
  const runtime = useRuntime();
  const location = useLocation();
  const navigate = useNavigate();
  const products = useProducts();
  const [palette, setPalette] = createSignal(false);
  const [sheet, setSheet] = createSignal(false);
  const [appearance, setAppearance] = createSignal(false);
  const [signingOut, setSigningOut] = createSignal(false);

  const area = createMemo(() => products.area(location.pathname, runtime.mode));
  const watcher = createWatcher(
    () => runtime.mode === "local" && ["dashboards", "visualizers"].includes(area().id),
    () => props.account?.username,
  );
  // A real page that this mode hides, such as Machines under `microscope web`.
  const hidden = createMemo(() => products.hides(location.pathname, runtime.mode));
  const workspace = createMemo(() => !hidden() && products.isWorkspace(location.pathname));
  const menuNavigation = () => workspace() && area().workspaceNavigation === "menu";

  const requestSignOut = () => setSigningOut(true);
  useRecordVisits(() => Boolean(props.account));

  // Without an account there is nowhere to navigate to. While services is still answering,
  // only the sign-in pages guess that there is none.
  const factor = useFormFactor();
  const signedOut = createMemo(
    () =>
      runtime.mode === "cloud" &&
      (props.account === null || (props.account === undefined && area().id === "auth")),
  );
  const strip = () => !menuNavigation() && (signedOut() || factor() === "phone");
  const fold = (): Fold => {
    if (menuNavigation() || factor() !== "desktop") return "sheet";
    return folded() ? "unfold" : "fold";
  };
  // The sheet stands in for the sidebar, so it goes when the sidebar comes back or has to go.
  createEffect(
    () => signedOut() || fold() !== "sheet",
    (gone) => {
      if (gone) {
        setSheet(false);
      }
    },
  );
  const toggle = () => (fold() === "sheet" ? setSheet(true) : setFolded(!folded()));
  const navigationItems: MenuEntry[] = [
    { kind: "separator", id: "navigation-separator" },
    {
      kind: "item",
      id: "search",
      label: "Search commands…",
      shortcut: "Ctrl+K",
      run: () => setPalette(true),
    },
    {
      kind: "item",
      id: "navigation",
      label: "Navigation and settings…",
      shortcut: "[",
      run: toggle,
    },
  ];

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
      ...products.nav(runtime.mode).map((each): Command => ({
        id: `go-${each.id}`,
        group: "Go to",
        title: each.label,
        run: () => navigate(each.base),
      })),
    ];
    const choose = (patch: Partial<Prefs>) => () => {
      setPrefs(patch);
      if (runtime.mode === "cloud" && props.account) {
        void savePreferences(patch).catch(() => {});
      }
    };
    const prefs: Command[] = [
      ...THEMES.map((each) => ({
        id: `theme-${each.id}`,
        group: "Theme",
        title: `Use the ${each.name} theme`,
        keywords: "appearance color",
        run: choose({ theme: each.id }),
      })),
      ...MODES.map((each) => ({
        id: `mode-${each}`,
        group: "Mode",
        title: `Use ${each} mode`,
        keywords: "appearance theme color dark light",
        run: choose({ mode: each }),
      })),
      ...[{ id: "theme" as const, label: "the theme's font" }, ...UI_FONTS].map((each) => ({
        id: `ui-font-${each.id}`,
        group: "Font",
        title: `Use ${each.label} for the interface`,
        keywords: "appearance typeface",
        run: choose({ uiFont: each.id }),
      })),
      ...[{ id: "theme" as const, label: "the theme's font" }, ...CODE_FONTS].map((each) => ({
        id: `code-font-${each.id}`,
        group: "Font",
        title: `Use ${each.label} for code`,
        keywords: "appearance typeface mono",
        run: choose({ codeFont: each.id }),
      })),
      ...DENSITIES.map((each) => ({
        id: `density-${each}`,
        group: "Density",
        title: `Use ${each} density`,
        keywords: "spacing size",
        run: choose({ density: each }),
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
    const layout: Command[] =
      signedOut() || fold() === "sheet"
        ? []
        : [
            {
              id: "sidebar",
              group: "View",
              title: folded() ? "Expand sidebar" : "Collapse sidebar",
              keywords: "navigation menu fold hide show",
              shortcut: "[",
              run: toggle,
            },
          ];
    return [...pageCommands(), ...goTo, ...account, ...layout, ...prefs];
  });

  const onKey = (event: KeyboardEvent) => {
    if (isPaletteKey(event)) {
      event.preventDefault();
      setSheet(false);
      setPalette((open) => !open);
    } else if (!signedOut() && isFoldKey(event)) {
      event.preventDefault();
      toggle();
    }
  };
  onSettled(() => {
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  const actions: AccountActions = {
    get account() {
      return props.account;
    },
    onSignOut: () => {
      setSheet(false);
      requestSignOut();
    },
    onOpenAppearance: () => {
      setSheet(false);
      setAppearance(true);
    },
  };

  return (
    <div
      class={styles.shell}
      data-area={area().id}
      data-layout={workspace() ? "workspace" : "page"}
      data-strip={strip() ? "" : undefined}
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
      <Show when={!menuNavigation()}>
        <Show
          when={strip()}
          fallback={
            <Sidebar {...actions} fold={fold()} onFold={toggle} onSearch={() => setPalette(true)} />
          }
        >
          <Strip
            signedOut={signedOut()}
            onMenu={() => setSheet(true)}
            onSearch={() => setPalette(true)}
          />
        </Show>
      </Show>
      <main id="main" tabindex="-1" class={workspace() ? styles.workspace : styles.page}>
        <Show when={!hidden()} fallback={<NotFound />}>
          {/* A page whose code failed to load, such as when the server went away, says so
              instead of spinning. Anything else is a bug, so it goes to the console too. */}
          <Errored fallback={(error) => <PageFailure error={error()} />}>
            <WatcherContext value={watcher}>
              <WorkspaceNavigation value={() => (menuNavigation() ? navigationItems : undefined)}>
                <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
              </WorkspaceNavigation>
            </WatcherContext>
          </Errored>
        </Show>
      </main>
      <Dialog open={sheet()} onClose={() => setSheet(false)} title="Navigation" variant="sheet">
        <Show when={sheet()}>
          <SheetContents {...actions} onClose={() => setSheet(false)} />
        </Show>
      </Dialog>
      {/* `microscope web` has no account to keep these in, so they stay in this browser. */}
      <Show when={runtime.mode === "local"}>
        <Dialog open={appearance()} onClose={() => setAppearance(false)} title="Theme and fonts">
          <Show when={appearance()}>
            <Loading fallback={<LoadingState label="Loading…" />}>
              <Appearance onChange={setPrefs} />
            </Loading>
          </Show>
        </Dialog>
      </Show>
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
