import { useLocation } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createSignal, For, onSettled, Show } from "solid-js";

import { fetchOrgs, type Org } from "../orgs/api";
import { SignedIn } from "../orgs/Frame";
import { uniqueId } from "../ui/focus";
import {
  CAPABILITIES,
  CAPABILITY_LABEL,
  CAPABILITY_USE,
  type Capability,
  type MachineState,
  type OwnerId,
  STATE_LABEL,
} from "./api";

import styles from "./machines.module.css";

const PAGES = [
  { href: "/app/machines", label: "Machines" },
  { href: "/app/machines/add", label: "Add a machine" },
  { href: "/app/machines/keys", label: "Enrollment keys" },
] as const;

/** Every Machines page: a title, links between the pages, and a guard for signed-out visitors. */
export function MachinesFrame(props: {
  title: string;
  prefix?: JSX.Element;
  children: JSX.Element;
}) {
  const location = useLocation();
  return (
    <div class={styles.page}>
      <Show when={props.prefix}>
        <p class={styles.prefix}>{props.prefix}</p>
      </Show>
      <h1 class={styles.title}>{props.title}</h1>
      <nav class={styles.tabs} aria-label="Machines pages">
        <For each={PAGES}>
          {(page) => (
            <a
              href={page.href}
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
  const choices = () => [
    { value: 0, label: "Personal" },
    ...(props.orgs ?? [])
      // The org in the URL stays listed, so the picker never claims a different owner.
      .filter((org) => !props.ownersOnly || org.role === "owner" || org.id === props.value)
      .map((org) => ({ value: org.id, label: org.name })),
  ];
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
