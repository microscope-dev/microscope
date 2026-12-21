import type { JSX } from "@solidjs/web";
import { For, Show } from "solid-js";

import styles from "./MasterDetail.module.css";

/** Whether a path is a page itself or one under it. */
export const isUnder = (pathname: string, base: string): boolean =>
  pathname === base || pathname.startsWith(`${base}/`);

/**
 * A list of things in a sidebar on the left, and the one that is open on the right. On a phone
 * the sidebar folds into a row of links above the page.
 */
export function MasterDetail(props: {
  title?: string;
  /** Names the sidebar's navigation landmark. */
  navLabel: string;
  nav: JSX.Element;
  footer?: JSX.Element;
  children: JSX.Element;
}) {
  return (
    <div class={styles.masterDetail}>
      <aside class={styles.sidebar}>
        <Show when={props.title}>
          <div class={styles.sidebarTitle}>{props.title}</div>
        </Show>
        <nav class={styles.nav} aria-label={props.navLabel}>
          {props.nav}
        </nav>
        <Show when={props.footer}>
          <div class={styles.sidebarFooter}>{props.footer}</div>
        </Show>
      </aside>
      <div class={styles.detailPane}>{props.children}</div>
    </div>
  );
}

/** A labelled group of sidebar links, with an optional control beside the label. */
export function NavGroup(props: { label?: string; action?: JSX.Element; children: JSX.Element }) {
  return (
    <div class={styles.navGroup}>
      <Show when={props.label !== undefined || props.action !== undefined}>
        <div class={styles.navGroupHeader}>
          <span class={styles.navGroupLabel}>{props.label}</span>
          {props.action}
        </div>
      </Show>
      {props.children}
    </div>
  );
}

/** A small icon link beside a group's label, such as the group's settings. */
export function NavGroupAction(props: {
  href: string;
  label: string;
  title: string;
  current: boolean;
  children: JSX.Element;
}) {
  return (
    <a
      href={props.href}
      class={styles.groupAction}
      aria-label={props.label}
      title={props.title}
      aria-current={props.current ? "page" : undefined}
    >
      {props.children}
    </a>
  );
}

/** One sidebar entry, with optional quiet text or a count on its right. */
export function NavLink(props: {
  href: string;
  current: boolean;
  children: JSX.Element;
  meta?: string;
  count?: number;
}) {
  return (
    <a href={props.href} class={styles.navLink} aria-current={props.current ? "page" : undefined}>
      <span class={styles.navLabel}>{props.children}</span>
      <Show when={props.meta}>{(meta) => <span class={styles.navMeta}>{meta()}</span>}</Show>
      <Show when={props.count}>
        {(count) => (
          <span class={styles.count} aria-label={`${count()} waiting`}>
            {count()}
          </span>
        )}
      </Show>
    </a>
  );
}

/** Says a group has nothing in it. Hidden on a phone, where groups fold away. */
export function NavEmpty(props: { children: JSX.Element }) {
  return <span class={styles.emptyGroup}>{props.children}</span>;
}

/** The title of the open item, with where it lives above it and actions on the right. */
export function DetailHeader(props: {
  breadcrumb?: string;
  title: string;
  badge?: string;
  /** Says what the badge means, on hover. */
  badgeTitle?: string;
  actions?: JSX.Element;
}) {
  return (
    <div class={styles.header}>
      <div class={styles.headerText}>
        <Show when={props.breadcrumb}>
          {(crumb) => <span class={styles.breadcrumb}>{crumb()}</span>}
        </Show>
        <div class={styles.titleRow}>
          <h1 class={styles.pageTitle}>{props.title}</h1>
          <Show when={props.badge}>
            {(badge) => (
              <span class={styles.titleBadge} title={props.badgeTitle}>
                {badge()}
              </span>
            )}
          </Show>
        </div>
      </div>
      <Show when={props.actions}>
        <div class={styles.headerActions}>{props.actions}</div>
      </Show>
    </div>
  );
}

export interface RouteTab {
  href: string;
  label: string;
  current: boolean;
}

/** Links between the pages of the open item, styled as tabs. Each one is a real URL. */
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
