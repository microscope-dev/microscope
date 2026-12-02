import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { isStatus } from "../auth/errors";
import { createLoad, type Loaded, shown } from "../profiler/async";
import { EmptyState, ErrorState, LoadingState } from "../ui/States";
import { int } from "../url";
import { useQuery } from "../useQuery";
import { fetchMachines, fetchOverview, type Machine } from "./api";
import { EnrollCommand, type Minted, NewKeyForm } from "./NewKey";
import { MachinesFrame, OwnerSelect, ownerName, ownerOf, StateBadge, useOrgs } from "./parts";

import styles from "./machines.module.css";

const SCHEMA = { owner: int(0) };

/** How often the page asks whether the new key's first machine has reported in. */
const POLL_MS = 1_000;

const failure = <T,>(state: Loaded<T>) => (state.kind === "error" ? { error: state.error } : null);

/** /app/machines/add: make a key, copy one command, and watch the machine arrive. */
export function AddPage() {
  return (
    <MachinesFrame title="Add a machine">
      <Add />
    </MachinesFrame>
  );
}

function Add() {
  const [query, setQuery] = useQuery(SCHEMA);
  const orgs = useOrgs();
  const org = createMemo(() => ownerOf(query().owner));
  const [minted, setMinted] = createSignal<Minted | null>(null);
  // A key's secret belongs to its owner's page, including after Back or Forward.
  createEffect(org, () => {
    setMinted(null);
  });
  const overview = createLoad(
    () => ({ org: org() }),
    (key) => fetchOverview(key.org),
  );
  return (
    <>
      <section class={styles.section} aria-label="Key">
        <h2 class={styles.heading}>1. Choose where it goes</h2>
        <div class={styles.toolbar}>
          <OwnerSelect
            orgs={orgs()}
            value={org()}
            ownersOnly
            onChange={(next) => setQuery({ owner: next ?? 0 })}
          />
        </div>
        <Show
          when={!isStatus(failure(overview())?.error, 404) && shown(overview())}
          fallback={
            <Show when={failure(overview())} fallback={<LoadingState label="Loading…" />}>
              {(failed) =>
                isStatus(failed().error, 404) ? (
                  <EmptyState title="You are not in this organization">
                    <a href="/app/machines/add">Add one of your own</a>.
                  </EmptyState>
                ) : (
                  <ErrorState title="Could not load the organization" error={failed().error} />
                )
              }
            </Show>
          }
        >
          {(found) => (
            <Show
              when={found().role === "owner"}
              fallback={
                <p class={styles.muted}>
                  Only owners of {ownerName(orgs(), org())} can add machines. Ask one for a key.
                </p>
              }
            >
              <Show
                when={found().agents_on}
                fallback={
                  <p class={styles.muted}>This server is not accepting agents right now.</p>
                }
              >
                <NewKeyForm
                  org={org()}
                  environments={found().environments}
                  tags={found().tags}
                  submit="Make key and show the command"
                  onMinted={setMinted}
                />
              </Show>
            </Show>
          )}
        </Show>
      </section>
      {/* Keyed, so each new key gets its own wait from scratch. */}
      <Show when={minted()} keyed>
        {(key) => (
          <>
            <section class={styles.section} aria-label="Run">
              <h2 class={styles.heading}>2. Run the agent</h2>
              <EnrollCommand minted={key} />
            </section>
            <section class={styles.section} aria-label="Connection">
              <h2 class={styles.heading}>3. Wait for it</h2>
              <Waiting minted={key} />
            </section>
          </>
        )}
      </Show>
    </>
  );
}

/**
 * Asks services every second for machines enrolled with the new key, and stops once one is
 * online. The status is a live region, so a screen reader hears the machine arrive.
 */
function Waiting(props: { minted: Minted }) {
  const [machines, setMachines] = createSignal<readonly Machine[]>([]);
  const [error, setError] = createSignal<unknown>(null);
  const online = () => machines().filter((each) => each.state === "live");
  onSettled(() => {
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const ask = async () => {
      try {
        const page = await fetchMachines({
          org: props.minted.org,
          q: "",
          state: "any",
          capability: null,
          environment: null,
          tags: "",
          key: props.minted.id,
          after: null,
          limit: 100,
        });
        if (stopped) {
          return;
        }
        setMachines(page.machines);
        setError(null);
      } catch (failed) {
        if (stopped) {
          return;
        }
        setError(failed);
      }
      if (!stopped && online().length === 0) {
        timer = setTimeout(() => void ask(), POLL_MS);
      }
    };
    void ask();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  });
  return (
    <>
      <div role="status" class={styles.waiting}>
        <Show
          when={online().length > 0}
          fallback={<span class={styles.muted}>Waiting for the first heartbeat…</span>}
        >
          <span class={styles.connected}>
            Connected.{" "}
            {online().length === 1
              ? `${online()[0]?.hostname} is`
              : `${online().length} machines are`}{" "}
            online.
          </span>
        </Show>
      </div>
      <Show when={machines().length > 0}>
        <ul class={styles.list} aria-label="Enrolled machines">
          <For each={machines()}>
            {(machine) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <a href={`/app/machines/${machine.id}`}>{machine.hostname}</a>
                  <span class={styles.muted}>{machine.primary_ip ?? ""}</span>
                </span>
                <StateBadge state={machine.state} />
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show when={error()}>
        {(failed) => <ErrorState title="Could not check for the machine" error={failed()} />}
      </Show>
    </>
  );
}
