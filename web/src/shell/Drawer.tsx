import { For, Show } from "solid-js";

import { useRuntime } from "../runtime";
import { Dialog } from "../ui/Dialog";
import { aria, uniqueId } from "../ui/focus";
import type { MenuEntry } from "../ui/Menu";
import type { Account } from "./account";
import { workspaceMenus } from "./chrome";
import { prefEntries, useArea, useNavProducts, useSignInHref } from "./TopBar";

import styles from "./Drawer.module.css";

export interface DrawerProps {
  open: boolean;
  onClose: () => void;
  account: Account | null;
  onSignOut: () => void;
  onOpenAppearance: () => void;
}

/** The phone navigation: everything the desktop top bar holds, stacked in a side sheet. */
export function Drawer(props: DrawerProps) {
  const runtime = useRuntime();
  const area = useArea();
  const nav = useNavProducts();
  const settingsId = uniqueId("drawer-settings");
  const signInHref = useSignInHref();

  const runEntry = (entry: MenuEntry) => {
    if (
      entry.kind === "separator" ||
      entry.kind === "link" ||
      (entry.kind === "item" && entry.disabled)
    ) {
      return;
    }
    props.onClose();
    entry.run();
  };

  const Entries = (each: { entries: readonly MenuEntry[] }) => (
    <ul class={styles.list}>
      <For each={each.entries.filter((entry) => entry.kind !== "separator")}>
        {(entry) => (
          <li>
            <Show
              when={entry.kind === "link" ? entry : false}
              fallback={
                <button
                  type="button"
                  class={styles.row}
                  aria-pressed={entry.kind === "radio" ? aria(entry.checked) : undefined}
                  aria-disabled={entry.kind === "item" && entry.disabled ? "true" : undefined}
                  onClick={() => runEntry(entry)}
                >
                  {"label" in entry ? entry.label : ""}
                </button>
              }
            >
              {(link) => (
                <a href={link().href} class={styles.row}>
                  {link().label}
                </a>
              )}
            </Show>
          </li>
        )}
      </For>
    </ul>
  );

  return (
    <Dialog open={props.open} onClose={props.onClose} title="Navigation" variant="drawer">
      {/* Closing on any link click covers both navigation and same-page links. */}
      {/* oxlint-disable-next-line jsx-a11y/click-events-have-key-events, jsx-a11y/no-static-element-interactions */}
      <div
        class={styles.sections}
        onClick={(event) => {
          if (event.target instanceof Element && event.target.closest("a")) {
            props.onClose();
          }
        }}
      >
        <nav aria-label="Products">
          <ul class={styles.list}>
            <For each={nav()}>
              {(each) => (
                <li>
                  <a
                    href={each.base}
                    class={styles.row}
                    aria-current={area().id === each.id ? "page" : undefined}
                  >
                    {each.label}
                  </a>
                </li>
              )}
            </For>
          </ul>
        </nav>

        <For each={workspaceMenus()}>
          {(menu) => (
            <section aria-label={menu.label}>
              <h3 class={styles.heading}>{menu.label}</h3>
              <Entries entries={menu.items} />
            </section>
          )}
        </For>

        <section aria-labelledby={settingsId}>
          <h3 id={settingsId} class={styles.heading}>
            {props.account?.username ?? "Settings"}
          </h3>
          <Show when={runtime.mode === "cloud"}>
            <ul class={styles.list}>
              <Show
                when={props.account}
                fallback={
                  <li>
                    <a href={signInHref()} class={styles.row}>
                      Sign in
                    </a>
                  </li>
                }
              >
                <li>
                  <a href="/app/account" class={styles.row}>
                    Account
                  </a>
                </li>
                <li>
                  <a href="/app/orgs" class={styles.row}>
                    Organizations
                  </a>
                </li>
                <Show when={props.account?.superAdmin}>
                  <li>
                    <a href="/app/admin" class={styles.row}>
                      Admin
                    </a>
                  </li>
                </Show>
                <li>
                  <button
                    type="button"
                    class={styles.row}
                    onClick={() => {
                      props.onClose();
                      props.onSignOut();
                    }}
                  >
                    Sign out
                  </button>
                </li>
              </Show>
            </ul>
          </Show>
          <Show when={runtime.mode === "local"}>
            <Entries entries={prefEntries(props.onOpenAppearance)} />
          </Show>
        </section>
      </div>
    </Dialog>
  );
}
