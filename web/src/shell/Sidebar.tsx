import { useLocation } from "@solidjs/router";
import { createMemo, For, Show } from "solid-js";

import { isSignInPage, nextFrom, withNext } from "../auth/next";
import { ALL, ownerIn, sectionAt, sectionHref, sectionNames } from "../home/sections";
import { type IconName, SymbolIcon } from "../home/SymbolIcon";
import { dashboardAt } from "../links";
import { DENSITIES, MODES, prefs, setPrefs } from "../prefs";
import { useProducts } from "../product";
import { useRuntime } from "../runtime";
import { aria } from "../ui/focus";
import { MenuIcon, SearchIcon, SettingsIcon, SidebarIcon } from "../ui/icons";
import { Menu, type MenuEntry } from "../ui/Menu";
import type { Account } from "./account";

import styles from "./Sidebar.module.css";

interface Entry {
  label: string;
  icon: IconName;
  href: () => string;
  current: () => "page" | "true" | undefined;
}

/** The nav, in groups. The entries stay the same objects, so a click keeps focus on its link. */
function useEntries(): readonly (readonly Entry[])[] {
  const runtime = useRuntime();
  const location = useLocation();
  const products = useProducts();
  const area = createMemo(() => products.area(location.pathname, runtime.mode).id);
  const listed = products.nav(runtime.mode).flatMap(({ id, label, base, nav }): Entry[] =>
    nav
      ? [
          {
            label,
            icon: nav.icon,
            href: () => base,
            current: () =>
              area() === id ? (location.pathname === base ? "page" : "true") : undefined,
          },
        ]
      : [],
  );
  if (runtime.mode === "local") {
    return [listed];
  }

  const at = createMemo(() => sectionAt(location.pathname));
  // Moving between lists keeps the organization you are looking at.
  const owner = createMemo(() => ownerIn(location.search));
  const current = (name: "Live" | (typeof sectionNames)[number]) => () => {
    const here = at();
    return here?.name === name ? (here.exact ? "page" : "true") : undefined;
  };
  const [recent, ...rest] = sectionNames.map((name): Entry => ({
    label: name,
    icon: name,
    href: () => sectionHref(name, owner()),
    current: current(name),
  }));
  return [
    recent ? [recent] : [],
    [...rest, ...listed],
    [
      {
        label: "Live fleet",
        icon: "Live",
        href: () => dashboardAt({ org: owner() === ALL ? 0 : owner() }),
        current: current("Live"),
      },
    ],
  ];
}

function MainNav(props: { rail: boolean }) {
  const groups = useEntries();
  return (
    <nav class={styles.nav} aria-label="Main">
      <For each={groups}>
        {(group) => (
          <ul class={styles.group}>
            <For each={group}>
              {(entry) => (
                <li>
                  <a
                    href={entry.href()}
                    class={styles.item}
                    aria-current={entry.current()}
                    title={props.rail ? entry.label : undefined}
                  >
                    <SymbolIcon name={entry.icon} />
                    <span class={styles.label}>{entry.label}</span>
                  </a>
                </li>
              )}
            </For>
          </ul>
        )}
      </For>
    </nav>
  );
}

const capitalize = (word: string) => `${word[0]?.toUpperCase() ?? ""}${word.slice(1)}`;

/** The appearance choices of `microscope web`, which has no account page to hold them. */
const prefEntries = (onOpenAppearance: () => void): MenuEntry[] => [
  { kind: "item", id: "appearance", label: "Theme and fonts…", run: onOpenAppearance },
  { kind: "separator", id: "appearance-separator" },
  ...MODES.map((each): MenuEntry => ({
    kind: "radio",
    id: `mode-${each}`,
    label: `Mode: ${capitalize(each)}`,
    checked: prefs().mode === each,
    run: () => setPrefs({ mode: each }),
  })),
  { kind: "separator", id: "prefs-separator" },
  ...DENSITIES.map((each): MenuEntry => ({
    kind: "radio",
    id: `density-${each}`,
    label: `Density: ${capitalize(each)}`,
    checked: prefs().density === each,
    run: () => setPrefs({ density: each }),
  })),
];

export interface AccountActions {
  /** The signed-in account, null when nobody is, and undefined until services has answered. */
  account: Account | null | undefined;
  onSignOut: () => void;
  onOpenAppearance: () => void;
}

/** The account menu, or in `microscope web` the settings menu. */
function AccountMenu(props: AccountActions & { rail: boolean }) {
  const runtime = useRuntime();
  const items = createMemo((): MenuEntry[] =>
    runtime.mode === "local"
      ? prefEntries(props.onOpenAppearance)
      : [
          { kind: "link", id: "account", label: "Account", href: "/app/account" },
          { kind: "link", id: "orgs", label: "Organizations", href: "/app/orgs" },
          ...(props.account?.superAdmin
            ? [{ kind: "link" as const, id: "admin", label: "Admin", href: "/app/admin" }]
            : []),
          { kind: "item", id: "sign-out", label: "Sign out", run: props.onSignOut },
        ],
  );
  return (
    <Show when={runtime.mode === "local" || props.account}>
      <Menu
        label={
          <Show
            when={props.account}
            fallback={
              <>
                <SettingsIcon />
                <span class={styles.label}>Settings</span>
              </>
            }
          >
            {(account) => (
              <>
                <span class={styles.avatar} aria-hidden="true">
                  {account().username[0]?.toUpperCase()}
                </span>
                <span class={styles.label}>
                  <span class="visually-hidden">Account: </span>
                  {account().username}
                </span>
              </>
            )}
          </Show>
        }
        title={props.rail ? (props.account?.username ?? "Settings") : undefined}
        items={items()}
        placement="top-start"
        triggerClass={styles.item ?? ""}
      />
    </Show>
  );
}

export function BrandMark() {
  return (
    <svg class={styles.mark} viewBox="80 80 864 864" aria-hidden="true">
      <use href={`${import.meta.env.BASE_URL}logo.svg#mark`} />
    </svg>
  );
}

function Brand() {
  return (
    // The router marks links to the open page as current; only the nav should say that.
    <a href="/app" class={styles.brand} aria-current="false" aria-label="Microscope">
      <BrandMark />
      <span class={styles.label}>
        <svg class={styles.wordmark} viewBox="53 9.5 175.5 23" aria-hidden="true">
          <use href={`${import.meta.env.BASE_URL}logo.svg#wordmark`} />
        </svg>
      </span>
    </a>
  );
}

function SearchButton(props: { rail?: boolean; onSearch: () => void }) {
  return (
    <button
      type="button"
      class={[styles.item, styles.search]}
      aria-keyshortcuts="Control+K Meta+K"
      title={props.rail ? "Search (Ctrl K)" : undefined}
      onClick={() => props.onSearch()}
    >
      <SearchIcon />
      <span class={styles.label}>Search</span>
      <kbd aria-hidden="true">Ctrl K</kbd>
    </button>
  );
}

/** What the fold button does: fold the sidebar, or open the sheet where there is no room. */
export type Fold = "fold" | "unfold" | "sheet";
const FOLD_LABEL: Record<Fold, string> = {
  fold: "Collapse sidebar",
  unfold: "Expand sidebar",
  sheet: "Open navigation",
};

/** The left edge of every page. As a rail it shows only icons, which name themselves on hover. */
export function Sidebar(
  props: AccountActions & { fold: Fold; onFold: () => void; onSearch: () => void },
) {
  const rail = () => props.fold !== "fold";
  return (
    <header class={styles.sidebar} data-sidebar data-rail={rail() ? "" : undefined}>
      <div class={styles.top}>
        <Brand />
        <button
          type="button"
          class={[styles.item, styles.fold]}
          aria-label={FOLD_LABEL[props.fold]}
          aria-expanded={props.fold === "sheet" ? undefined : aria(!rail())}
          aria-keyshortcuts={props.fold === "sheet" ? undefined : "["}
          title={`${FOLD_LABEL[props.fold]}${props.fold === "sheet" ? "" : " ([)"}`}
          onClick={() => props.onFold()}
        >
          <SidebarIcon />
        </button>
      </div>
      <SearchButton rail={rail()} onSearch={props.onSearch} />
      <MainNav rail={rail()} />
      <AccountMenu {...props} rail={rail()} />
    </header>
  );
}

/** What the navigation sheet holds, for screens without room for the sidebar. */
export function SheetContents(props: AccountActions & { onClose: () => void }) {
  return (
    // Following a link closes the sheet, even a link to the page already open.
    // oxlint-disable-next-line jsx-a11y/click-events-have-key-events, jsx-a11y/no-static-element-interactions
    <div
      class={styles.sheet}
      onClick={(event) => {
        if (event.target instanceof Element && event.target.closest("a")) {
          props.onClose();
        }
      }}
    >
      <MainNav rail={false} />
      <AccountMenu {...props} rail={false} />
    </div>
  );
}

/** The sign-in link, which comes back to this page afterwards. */
function useSignInHref(): () => string {
  const location = useLocation();
  // On a sign-in page, keep where that page was going to send you.
  return () =>
    isSignInPage(location.pathname)
      ? withNext("/app/login", nextFrom(location.search))
      : withNext("/app/login", `${location.pathname}${location.search}`);
}

/** A slim strip in place of the sidebar, on phones and while nobody is signed in. */
export function Strip(props: { signedOut: boolean; onMenu: () => void; onSearch: () => void }) {
  const signInHref = useSignInHref();
  return (
    <header class={styles.strip} data-sidebar>
      <Show when={!props.signedOut}>
        <button
          type="button"
          class={[styles.item, styles.fold]}
          aria-label={FOLD_LABEL.sheet}
          onClick={() => props.onMenu()}
        >
          <MenuIcon />
        </button>
      </Show>
      <Brand />
      <SearchButton onSearch={props.onSearch} />
      <Show when={props.signedOut}>
        <a href={signInHref()} class={styles.item}>
          Sign in
        </a>
      </Show>
    </header>
  );
}
