import { For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { machinesAt, profilerAt } from "../links";
import type { Overview } from "../machines/api";
import { ErrorState } from "../ui/States";
import { type Fleet, fetchFleets, type Owner } from "./api";
import { Panel } from "./Panel";

import styles from "./home.module.css";

type Group = Overview["groups"][number];

const ENVIRONMENT = "deployment.environment";

const machines = (count: number) => `${count} machine${count === 1 ? "" : "s"}`;

const enrolled = (group: Pick<Group, "live" | "quiet" | "stopped">) =>
  group.live + group.quiet + group.stopped;

/** The live fleet in the Profiler, at one environment or all of them. */
const profile = (owner: Owner, environment: string | null) =>
  profilerAt({
    org: owner.org ?? 0,
    filter: environment === null ? [] : [{ key: ENVIRONMENT, value: environment }],
  });

/** What changed in the last day, in words. */
function changes(group: Group): string {
  return [
    group.enrolled_24h > 0 ? `${group.enrolled_24h} enrolled` : "",
    group.went_quiet_24h > 0 ? `${group.went_quiet_24h} went quiet` : "",
    group.stopped_24h > 0 ? `${group.stopped_24h} stopped` : "",
  ]
    .filter((each) => each !== "")
    .join(", ");
}

function Environment(props: { owner: Owner; group: Group }) {
  const label = () => (props.group.environment === "" ? "No environment" : props.group.environment);
  const state = () => (props.group.live > 0 ? "live" : props.group.quiet > 0 ? "quiet" : "stopped");
  const rest = () =>
    [
      props.group.quiet > 0 ? `${props.group.quiet} quiet` : "",
      props.group.stopped > 0 ? `${props.group.stopped} stopped` : "",
    ]
      .filter((each) => each !== "")
      .join(" · ");

  return (
    <li class={styles.env} data-environment={props.group.environment}>
      <span class={styles.envName}>
        <span class={styles.dot} data-state={state()} aria-hidden="true" />
        {label()}
      </span>
      <span class={styles.count}>
        {props.group.live} <span class={styles.meta}>live</span>
      </span>
      <Show when={rest()}>
        <span class={styles.meta}>{rest()}</span>
      </Show>
      <Show when={changes(props.group)}>
        <span class={styles.meta}>Last 24 hours: {changes(props.group)}</span>
      </Show>
      <span class={styles.envLinks}>
        {/* An environment of "" has no tag to filter on, so it opens the whole fleet. */}
        <a
          href={profile(
            props.owner,
            props.group.environment === "" ? null : props.group.environment,
          )}
          aria-label={`Live profile of ${label()} in ${props.owner.name}`}
        >
          Live profile
        </a>
        <a
          href={machinesAt(props.owner.org, props.group.environment)}
          aria-label={`Machines in ${label()} in ${props.owner.name}`}
        >
          Machines
        </a>
      </span>
    </li>
  );
}

function OwnerFleet(props: { fleet: Fleet & { overview: Overview } }) {
  const owner = () => props.fleet.owner;
  const total = () => props.fleet.overview.total;
  const groups = () => props.fleet.overview.groups.filter((group) => enrolled(group) > 0);

  return (
    <section class={styles.owner} aria-label={`${owner().name} fleet`}>
      <div class={styles.ownerHead}>
        <span class={styles.ownerSummary}>
          <h3 class={styles.ownerName}>{owner().name}</h3>
          <span class={styles.meta}>
            {total().live} of {machines(enrolled(total()))} live
          </span>
        </span>
        <a
          class={styles.more}
          href={profile(owner(), null)}
          aria-label={`Profile every environment in ${owner().name}`}
        >
          Profile every environment
        </a>
      </div>
      <ul class={styles.envs} aria-label={`${owner().name} environments`}>
        <For each={groups()}>{(group) => <Environment owner={owner()} group={group} />}</For>
      </ul>
    </section>
  );
}

const failed = (fleet: Fleet): fleet is Fleet & { error: unknown } => "error" in fleet;

const hasMachines = (fleet: Fleet): fleet is Fleet & { overview: Overview } =>
  "overview" in fleet && enrolled(fleet.overview.total) > 0;

/**
 * Every fleet the person can see, by owner and environment, each a click from its live
 * profile. Owners without machines stay out of the way.
 */
export function FleetPanel(props: { owners: () => Promise<Owner[]> }) {
  const load = useLoad(async () => fetchFleets(await props.owners()));

  return (
    <Panel title="Fleet" more={{ href: machinesAt(null), label: "All machines" }}>
      <Loaded load={load} what="the fleet">
        {(fleets) => (
          <div class={styles.owners}>
            <For each={fleets().filter((fleet) => hasMachines(fleet))}>
              {(fleet) => <OwnerFleet fleet={fleet} />}
            </For>
            <For each={fleets().filter((fleet) => failed(fleet))}>
              {(fleet) => (
                <ErrorState
                  title={`Could not load ${fleet.owner.name}'s fleet`}
                  error={fleet.error}
                  onRetry={() => void load.reload()}
                />
              )}
            </For>
            <Show when={fleets().every((fleet) => "overview" in fleet && !hasMachines(fleet))}>
              <div class={styles.empty}>
                <p class={styles.meta}>
                  No machines are reporting yet. Install the agent on a host to start profiling it.
                </p>
                <a class={styles.primary} href="/app/machines/add">
                  Add a machine
                </a>
              </div>
            </Show>
          </div>
        )}
      </Loaded>
    </Panel>
  );
}
