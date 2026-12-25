import { useNavigate } from "@solidjs/router";
import { createSignal, For, Show } from "solid-js";

import { useLoad } from "../account/Frame";
import { errorMessage } from "../auth/errors";
import { FormError } from "../auth/forms";
import { createProject, fetchUnknownProjects } from "../orgs/api";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";

import styles from "../ui/page.module.css";

export interface UnknownProjectOwner {
  org: number | null;
  name: string;
  canCreateProject?: boolean;
}

interface UnknownEntry {
  name: string;
  machines: number;
  org: number | null;
  ownerName: string;
  canCreate: boolean;
}

/**
 * Surfaces unknown `MICROSCOPE_PROJECT` env names arriving from agents (which currently land in
 * Unassigned) with a one-click button to create the missing project.
 */
export function UnknownProjects(props: {
  owners: readonly UnknownProjectOwner[];
  onCreated?: () => void;
}) {
  const navigate = useNavigate();
  const [creating, setCreating] = createSignal<string | null>(null);
  const [error, setError] = createSignal<string | null>(null);

  const load = useLoad(async (): Promise<UnknownEntry[]> => {
    const lists = await Promise.all(
      props.owners.map(async (owner) => {
        try {
          const items = await fetchUnknownProjects(owner.org);
          return items.map((item) => ({
            name: item.name,
            machines: item.machines,
            org: owner.org,
            ownerName: owner.name,
            canCreate: owner.canCreateProject === true,
          }));
        } catch {
          // Older servers or non-owner scopes simply omit unknown project hints.
          return [];
        }
      }),
    );
    return lists
      .flat()
      .toSorted((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase()));
  });

  const create = async (entry: UnknownEntry) => {
    const key = `${entry.org ?? 0}:${entry.name}`;
    setCreating(key);
    setError(null);
    try {
      const made = await createProject(entry.name, entry.org);
      props.onCreated?.();
      navigate(`/app/projects/${made.id}`);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setCreating(null);
    }
  };

  const entries = () => load.loaded()?.data ?? [];
  const multiOwner = () => props.owners.length > 1;

  return (
    <Show when={entries().length > 0}>
      <Section title="Unknown project names">
        <p class={styles.muted}>
          Agents reported these <code>MICROSCOPE_PROJECT</code> names, which do not match any
          project yet. Their telemetry is currently routed to Unassigned.
        </p>
        <FormError error={error()} />
        <ul class={styles.list} aria-label="Unknown project names">
          <For each={entries()}>
            {(entry) => {
              const key = `${entry.org ?? 0}:${entry.name}`;
              return (
                <li class={styles.row}>
                  <span class={styles.grow}>
                    <span>
                      <code>{entry.name}</code>
                    </span>
                    <span class={styles.muted}>
                      {entry.machines} {entry.machines === 1 ? "machine" : "machines"}
                      <Show when={multiOwner()}>, {entry.ownerName}</Show>
                    </span>
                  </span>
                  <Show when={entry.canCreate}>
                    <Button
                      variant="primary"
                      aria-disabled={aria(creating() === key)}
                      onClick={() => void create(entry)}
                    >
                      Create project
                    </Button>
                  </Show>
                </li>
              );
            }}
          </For>
        </ul>
      </Section>
    </Show>
  );
}
