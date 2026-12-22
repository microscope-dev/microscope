import type { JSX } from "@solidjs/web";
import { For, Show } from "solid-js";

import styles from "./PageFrame.module.css";

interface Parent {
  label: string;
  href: string;
  /** Runs before the link is followed, unless it opens elsewhere. It can prevent that. */
  onFollow?: ((event: MouseEvent) => void) | undefined;
}

const opensElsewhere = (event: MouseEvent) =>
  event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey;

export interface PageHeaderProps {
  /** The pages this one sits under, outermost first. */
  parents?: readonly Parent[] | undefined;
  title: string;
  badge?: string | undefined;
  /** Says what the badge means, on hover. */
  badgeTitle?: string | undefined;
  actions?: JSX.Element;
}

/** One line with where the page is, its title, and what you can do there. */
export function PageHeader(props: PageHeaderProps) {
  return (
    <div class={styles.header}>
      <div class={styles.where}>
        <Show when={props.parents?.length}>
          <nav class={styles.parents} aria-label="Breadcrumb">
            {/* The router would call a link to this page with another query current. */}
            <For each={props.parents}>
              {(parent) => (
                <span>
                  <a
                    href={parent.href}
                    title={parent.label}
                    aria-current="false"
                    onClick={(event) => {
                      if (!opensElsewhere(event)) parent.onFollow?.(event);
                    }}
                  >
                    {parent.label}
                  </a>
                </span>
              )}
            </For>
          </nav>
        </Show>
        <h1 class={styles.title}>{props.title}</h1>
        <Show when={props.badge}>
          {(badge) => (
            <span class={styles.badge} title={props.badgeTitle}>
              {badge()}
            </span>
          )}
        </Show>
      </div>
      <Show when={props.actions}>{(actions) => <div class={styles.actions}>{actions()}</div>}</Show>
    </div>
  );
}

export interface RouteTab {
  href: string;
  label: string;
  current: boolean;
}

/** Links between a thing's pages, styled as tabs. Each one is a real URL. */
export function RouteTabs(props: { label: string; tabs: readonly RouteTab[] }) {
  return (
    <nav class={styles.tabs} aria-label={props.label}>
      <For each={props.tabs}>
        {(tab) => (
          <a href={tab.href} class={styles.tab} aria-current={tab.current ? "page" : undefined}>
            {tab.label}
          </a>
        )}
      </For>
    </nav>
  );
}

/**
 * The frame of every page that is not a workspace: a header, tabs if it has them, and its
 * content. Content fills the screen; forms ask for a width that is comfortable to read.
 */
export function Page(
  props: PageHeaderProps & {
    tabs?: { label: string; items: readonly RouteTab[] };
    width?: "full" | "form";
    children?: JSX.Element;
  },
) {
  return (
    <div class={styles.page}>
      <PageHeader
        parents={props.parents}
        title={props.title}
        badge={props.badge}
        badgeTitle={props.badgeTitle}
        actions={props.actions}
      />
      <Show when={props.tabs}>
        {(tabs) => <RouteTabs label={tabs().label} tabs={tabs().items} />}
      </Show>
      <div class={[styles.content, props.width === "form" && styles.form]}>{props.children}</div>
    </div>
  );
}
