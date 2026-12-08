import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createContext, createEffect, For, Show, useContext } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { errorMessage, isStatus } from "../auth/errors";
import { useAction } from "../auth/forms";
import { withNext } from "../auth/next";
import { AppPage } from "../pages/Placeholder";
import { useRuntime } from "../runtime";
import { useSession } from "../shell/account";
import { aria, uniqueId } from "../ui/focus";
import { EmptyState, LoadingState } from "../ui/States";
import { toast } from "../ui/Toast";
import { fetchOrg, type Org } from "./api";

import styles from "./orgs.module.css";

/** Sends a signed-out visitor to sign in and back. Children render once someone is signed in. */
export function SignedIn(props: { children: JSX.Element }) {
  const session = useSession();
  const location = useLocation();
  const navigate = useNavigate();
  createEffect(
    () => ({ account: session.account(), here: `${location.pathname}${location.search}` }),
    ({ account, here }) => {
      if (account === null) {
        navigate(withNext("/app/login", here), { replace: true });
      }
    },
  );
  return (
    <Show when={session.account()} fallback={<LoadingState label="Loading…" />}>
      {props.children}
    </Show>
  );
}

/** A titled block on an org page. */
export function Section(props: { title: string; children: JSX.Element }) {
  return (
    <section class={styles.section} aria-label={props.title}>
      <h2 class={styles.heading}>{props.title}</h2>
      {props.children}
    </section>
  );
}

/** The org a page is about, and a way to ask services again after something changed it. */
export interface OrgView {
  org: () => Org;
  owner: () => boolean;
  reload: () => Promise<void>;
}

// Null outside an org; Solid throws on reading a context nobody set, so it needs a default.
const OrgContext = createContext<OrgView | null>(null);

export function useOrg(): OrgView {
  const view = useContext(OrgContext);
  if (!view) {
    throw new Error("useOrg needs an OrgFrame above it");
  }
  return view;
}

/** The org a page is about, or null on a page that is not about one. */
export const useOrgIfAny = (): OrgView | null => useContext(OrgContext);

/**
 * useAction for org pages. A 403 means services thinks this person can no longer do that, such
 * as when another owner just made them a member, and a 404 that they are no longer in the org,
 * so the org is loaded again and the page hides what they cannot do.
 */
export function useOrgAction<A extends unknown[]>(run: (...args: A) => Promise<void>) {
  const view = useOrg();
  return useAction(async (...args: A) => {
    try {
      await run(...args);
    } catch (error) {
      if (isStatus(error, 403) || isStatus(error, 404)) {
        // The reload may hide the form that failed along with its error, so say it here too.
        const why =
          error.status === 403 ? "Your role may have changed." : "The page was out of date.";
        toast({ message: `${errorMessage(error)} ${why}`, tone: "err" });
        void view.reload();
      }
      throw error;
    }
  });
}

export const SECTIONS = ["members", "teams", "projects", "sso", "data", "settings"] as const;
export type OrgSection = (typeof SECTIONS)[number];

const LABELS: Record<OrgSection, string> = {
  members: "Members",
  teams: "Teams",
  projects: "Projects",
  sso: "Single sign-on",
  data: "Data",
  settings: "Settings",
};

export const orgHref = (id: number, section: OrgSection = "members") =>
  section === "members" ? `/app/orgs/${id}` : `/app/orgs/${id}/${section}`;

function Tabs(props: { org: Org; current: OrgSection; owner: boolean }) {
  const runtime = useRuntime();
  const shown = () =>
    SECTIONS.filter(
      (section) =>
        section !== "sso" || (props.owner && runtime.mode === "cloud" && runtime.features.sso.saml),
    );
  return (
    <nav class={styles.tabs} aria-label="Organization pages">
      <For each={shown()}>
        {(section) => (
          <a
            href={
              section === "data"
                ? `/app/orgs/${props.org.id}/data/collection`
                : orgHref(props.org.id, section)
            }
            class={styles.tab}
            aria-current={props.current === section ? "page" : undefined}
          >
            {LABELS[section]}
          </a>
        )}
      </For>
    </nav>
  );
}

/**
 * The frame of every page about one org: its name under a subtle Organizations prefix, links
 * between its pages, and the org itself for the page to read through useOrg.
 */
export function OrgFrame(props: { id: number; section: OrgSection; children: JSX.Element }) {
  const load = useLoad(() => fetchOrg(props.id));
  return (
    <Show
      when={!isStatus(load.error(), 404)}
      fallback={
        <AppPage title="Organization not found">
          <EmptyState title="You are not in this organization">
            It may have been deleted, or you may have left it. <a href="/app/orgs">See yours</a>.
          </EmptyState>
        </AppPage>
      }
    >
      <Loaded load={load} what="the organization">
        {(org) => {
          const view: OrgView = {
            org,
            owner: () => org().role === "owner",
            reload: load.reload,
          };
          return (
            <OrgContext value={view}>
              <div class={styles.page}>
                <p class={styles.prefix}>
                  <a href="/app/orgs">Organizations</a> /
                </p>
                <h1 class={styles.title}>
                  {org().name}
                  <span class={styles.badge}>{view.owner() ? "Owner" : "Member"}</span>
                </h1>
                <Tabs org={org()} current={props.section} owner={view.owner()} />
                {props.children}
              </div>
            </OrgContext>
          );
        }}
      </Loaded>
    </Show>
  );
}

/** A labelled native select. Native keeps keyboard, phone pickers, and screen readers right. */
export function Select<T extends string>(props: {
  label: string;
  /** Keep the label for assistive technology only, for selects in a row that names them. */
  hideLabel?: boolean;
  value: T;
  options: readonly { value: T; label: string }[];
  disabled?: boolean;
  name?: string;
  onChange?: (value: T) => void;
}) {
  const id = uniqueId("select");
  let select: HTMLSelectElement | undefined;
  // A page that saves a choice disables the select meanwhile. If services refuses it, the value
  // does not change, so nothing else would move the select back off the refused choice.
  createEffect(
    () => ({ value: props.value, disabled: props.disabled ?? false }),
    (now) => {
      if (select && !now.disabled) {
        select.value = now.value;
      }
    },
  );
  return (
    <span class={styles.field}>
      <label for={id} class={props.hideLabel ? styles.hidden : undefined}>
        {props.label}
      </label>
      <select
        ref={(element) => {
          select = element;
        }}
        id={id}
        name={props.name}
        class={styles.select}
        // Not the disabled attribute: that drops keyboard focus while a choice saves.
        aria-disabled={aria(props.disabled ?? false)}
        onChange={(event) => {
          if (props.disabled) {
            event.currentTarget.value = props.value;
            return;
          }
          props.onChange?.(event.currentTarget.value as T);
        }}
      >
        <For each={props.options}>
          {(option) => (
            <option value={option.value} selected={option.value === props.value}>
              {option.label}
            </option>
          )}
        </For>
      </select>
    </span>
  );
}
