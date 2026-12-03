import { useLocation, useNavigate } from "@solidjs/router";
import { createMemo, For, Show } from "solid-js";

import { type Area, AREAS, areaIn, NAV_AREAS } from "../areas";
import { isSignInPage, nextFrom, withNext } from "../auth/next";
import { DENSITIES, density, setDensity, setTheme, theme, THEMES } from "../prefs";
import { useRuntime } from "../runtime";
import { MenuIcon, SearchIcon, SettingsIcon } from "../ui/icons";
import { Menu, type MenuEntry, MenuGroup } from "../ui/Menu";
import type { Account } from "./account";
import { workspaceMenus } from "./chrome";

import styles from "./TopBar.module.css";

export interface TopBarProps {
  account: Account | null;
  onSignOut: () => void;
  onOpenPalette: () => void;
  onOpenDrawer: () => void;
}

const capitalize = (word: string) => `${word[0]?.toUpperCase() ?? ""}${word.slice(1)}`;

/** The theme and density choices, shared by the account menu and the drawer. */
export function prefEntries(): MenuEntry[] {
  return [
    ...THEMES.map((each): MenuEntry => ({
      kind: "radio",
      id: `theme-${each}`,
      label: `Theme: ${capitalize(each)}`,
      checked: theme() === each,
      run: () => setTheme(each),
    })),
    { kind: "separator", id: "prefs-separator" },
    ...DENSITIES.map((each): MenuEntry => ({
      kind: "radio",
      id: `density-${each}`,
      label: `Density: ${capitalize(each)}`,
      checked: density() === each,
      run: () => setDensity(each),
    })),
  ];
}

export function useVisibleAreas(): () => Area[] {
  const runtime = useRuntime();
  // Home is the cloud launcher; offline, /app only redirects to the Debugger.
  return () =>
    runtime.mode === "cloud"
      ? NAV_AREAS
      : NAV_AREAS.filter((area) => area !== "home" && !AREAS[area].cloudOnly);
}

/** The sign-in link, which comes back to this page afterwards. */
export function useSignInHref(): () => string {
  const location = useLocation();
  // On a sign-in page, keep where that page was going to send you.
  return () =>
    isSignInPage(location.pathname)
      ? withNext("/app/login", nextFrom(location.search))
      : withNext("/app/login", `${location.pathname}${location.search}`);
}

/** The current page's area. Cloud-only pages are "missing" in local mode. */
export function useArea(): () => Area {
  const runtime = useRuntime();
  const location = useLocation();
  return createMemo(() => areaIn(location.pathname, runtime.mode));
}

export function TopBar(props: TopBarProps) {
  const runtime = useRuntime();
  const area = useArea();
  const areas = useVisibleAreas();
  const go = useNavigate();
  const signInHref = useSignInHref();

  const accountItems = createMemo((): MenuEntry[] => {
    const account: MenuEntry[] =
      runtime.mode === "cloud" && props.account
        ? [
            { kind: "item", id: "account", label: "Account", run: () => go("/app/account") },
            { kind: "item", id: "orgs", label: "Organizations", run: () => go("/app/orgs") },
            { kind: "item", id: "sign-out", label: "Sign out", run: props.onSignOut },
            { kind: "separator", id: "account-separator" },
          ]
        : [];
    return [...account, ...prefEntries()];
  });

  return (
    <header class={styles.bar}>
      <button
        type="button"
        class={[styles.icon, styles.phoneOnly]}
        aria-label="Open navigation"
        onClick={() => props.onOpenDrawer()}
      >
        <MenuIcon />
      </button>

      <a href="/app" class={styles.brand}>
        <span class={styles.mark} aria-hidden="true">
          μ
        </span>
        <span class={styles.wideText}>Microscope</span>
      </a>

      <span class={[styles.title, styles.phoneOnly]}>{AREAS[area()].label}</span>

      <nav class={[styles.nav, styles.notPhone]} aria-label="Products">
        <For each={areas()}>
          {(each) => (
            <a
              href={AREAS[each].href}
              class={styles.navLink}
              aria-current={area() === each ? "page" : undefined}
            >
              {AREAS[each].label}
            </a>
          )}
        </For>
      </nav>

      <Show when={workspaceMenus().length > 0}>
        <MenuGroup label="Workspace menus" class={[styles.menus, styles.desktopOnly].join(" ")}>
          <For each={workspaceMenus()}>
            {(menu) => <Menu label={menu.label} items={menu.items} />}
          </For>
        </MenuGroup>
      </Show>

      <span class={styles.spacer} />

      <button
        type="button"
        class={styles.search}
        aria-keyshortcuts="Control+K Meta+K"
        onClick={() => props.onOpenPalette()}
      >
        <SearchIcon />
        <span class={styles.phoneText}>Search</span>
        <kbd class={styles.desktopOnly} aria-hidden="true">
          Ctrl K
        </kbd>
      </button>

      <Show
        when={runtime.mode === "local" || props.account}
        fallback={
          <a href={signInHref()} class={styles.signIn}>
            Sign in
          </a>
        }
      >
        <Menu
          label={
            <>
              <Show when={props.account} fallback={<SettingsIcon />}>
                {(account) => (
                  <span class={styles.avatar} aria-hidden="true">
                    {account().username[0]?.toUpperCase()}
                  </span>
                )}
              </Show>
              <Show when={props.account} fallback={<span class={styles.wideText}>Settings</span>}>
                {(account) => (
                  <span class={styles.wideText}>
                    <span class="visually-hidden">Account: </span>
                    {account().username}
                  </span>
                )}
              </Show>
            </>
          }
          items={accountItems()}
          placement="bottom-end"
        />
      </Show>
    </header>
  );
}
