import { useLocation } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createSignal, For, onSettled, Show } from "solid-js";

import { isStatus } from "../auth/errors";
import { SignedIn } from "../auth/SignedIn";
import { ownerIn, sections } from "../home/sections";
import { fetchOrgs, type Org } from "../orgs/api";
import { uniqueId } from "../ui/focus";
import { Page } from "../ui/PageFrame";
import { EmptyState, ErrorState } from "../ui/States";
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

/** The pages that bring machines in: links between them, and a guard for signed-out visitors. */
export function EnrollFrame(props: { title: string; children: JSX.Element }) {
  const location = useLocation();
  const owner = () => ownerIn(location.search);
  return (
    <Page
      parents={[{ label: "Machines", href: sections.Machines }]}
      title={props.title}
      width="form"
      tabs={{
        label: "Machines pages",
        items: PAGES.map(({ href, label }) => ({
          href: href + (owner() > 0 ? `?owner=${owner()}` : ""),
          label,
          current: location.pathname === href,
        })),
      }}
    >
      <SignedIn>{props.children}</SignedIn>
    </Page>
  );
}

/** Why an organization did not load. The children point someone who is not in it elsewhere. */
export function OrgFailure(props: { error: unknown; children: JSX.Element }) {
  return (
    <Show
      when={isStatus(props.error, 404)}
      fallback={<ErrorState title="Could not load the organization" error={props.error} />}
    >
      <EmptyState title="You are not in this organization">{props.children}</EmptyState>
    </Show>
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
