import { useLocation } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createSignal, For, onSettled, Show } from "solid-js";

import { SignedIn } from "../auth/SignedIn";
import { ownerFilter, sectionHref } from "../home/sections";
import { fetchOrgs, type Org } from "../orgs/api";
import { useBreadcrumbs } from "../shell/chrome";
import { uniqueId } from "../ui/focus";
import { decode } from "../url";
import {
  CAPABILITIES,
  CAPABILITY_LABEL,
  CAPABILITY_USE,
  type Capability,
  type MachineState,
  ownerChoices,
  type OwnerId,
  STATE_LABEL,
} from "./api";

import styles from "./machines.module.css";

const PAGES = [
  { href: "/app/machines/add", label: "Add a machine" },
  { href: "/app/machines/keys", label: "Enrollment keys" },
] as const;

/** Every Machines page: a title, links between the pages, and a guard for signed-out visitors. */
export function MachinesFrame(props: { title: string; listOwner?: number; children: JSX.Element }) {
  const location = useLocation();
  const owner = () => props.listOwner ?? decode(ownerFilter, location.search).owner;
  useBreadcrumbs(() => ({
    parents: [{ label: "Machines", href: sectionHref("Machines", owner()) }],
    current: props.title,
  }));
  return (
    <div class={styles.page}>
      <h1 class={styles.title}>{props.title}</h1>
      <nav class={styles.tabs} aria-label="Machines pages">
        <For each={PAGES}>
          {(page) => (
            <a
              href={page.href + (owner() > 0 ? `?owner=${owner()}` : "")}
              class={styles.tab}
              aria-current={location.pathname === page.href ? "page" : undefined}
            >
              {page.label}
            </a>
          )}
        </For>
      </nav>
      <SignedIn>{props.children}</SignedIn>
    </div>
  );
}

/** The orgs someone is in, loaded once; null until services answers. */
export function useOrgs(): () => readonly Org[] | null {
  const [orgs, setOrgs] = createSignal<readonly Org[] | null>(null);
  onSettled(() => {
    // Without the list the picker still offers the person's own machines.
    fetchOrgs().then(setOrgs, () => setOrgs([]));
  });
  return orgs;
}

/** The URL keeps 0 for the person's own machines, which services finds without an org. */
export const ownerOf = (org: number): OwnerId => (org === 0 ? null : org);

export const ownerName = (orgs: readonly Org[] | null, org: OwnerId) =>
  org === null
    ? "Personal"
    : (orgs?.find((each) => each.id === org)?.name ?? `Organization ${org}`);

/**
 * The GitHub-style owner filter: whose machines the page shows. Only owners can make keys, so
 * pages that make them pass ownersOnly.
 */
export function OwnerSelect(props: {
  orgs: readonly Org[] | null;
  value: OwnerId;
  ownersOnly?: boolean;
  onChange: (org: OwnerId) => void;
}) {
  const id = uniqueId("owner");
  const choices = () => ownerChoices(props.orgs, props.value, props.ownersOnly === true);
  return (
    <span class={styles.owner}>
      <label for={id}>Owner</label>
      <select
        id={id}
        class={styles.select}
        onChange={(event) => props.onChange(ownerOf(Number(event.currentTarget.value)))}
      >
        <For each={choices()}>
          {(choice) => (
            <option value={choice.value} selected={choice.value === (props.value ?? 0)}>
              {choice.label}
            </option>
          )}
        </For>
      </select>
    </span>
  );
}

export function StateBadge(props: { state: MachineState }) {
  return (
    <span class={styles.state} data-state={props.state}>
      {STATE_LABEL[props.state]}
    </span>
  );
}

/**
 * One badge per capability the agent can have. A missing one says what the agent cannot
 * record, since that is why an operator looks. Agents too old to report show nothing.
 */
export function CapabilityBadges(props: { capabilities: readonly string[] | undefined }) {
  const has = (capability: Capability) => props.capabilities?.includes(capability) ?? false;
  return (
    <Show
      when={props.capabilities}
      fallback={<p class={styles.muted}>This agent does not report its capabilities.</p>}
    >
      <ul class={styles.badges} aria-label="Capabilities">
        <For each={CAPABILITIES}>
          {(capability) => (
            <li
              class={styles.badge}
              data-has={has(capability) ? "" : undefined}
              title={`${has(capability) ? "Can record" : "Cannot record"} ${CAPABILITY_USE[capability]}`}
            >
              <span aria-hidden="true">{has(capability) ? "✓" : "✗"}</span>
              {CAPABILITY_LABEL[capability]}
              <span class={styles.hidden}>{has(capability) ? ": yes" : ": no"}</span>
            </li>
          )}
        </For>
      </ul>
    </Show>
  );
}

/** A label and its value in a facts list. Empty values say so instead of leaving a gap. */
export function Fact(props: { label: string; value: string | number | null | undefined }) {
  return (
    <>
      <dt>{props.label}</dt>
      <dd>{props.value === null || props.value === undefined ? "—" : String(props.value)}</dd>
    </>
  );
}
