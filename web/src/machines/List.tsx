import { useNavigate } from "@solidjs/router";
import { createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { isStatus } from "../auth/errors";
import type { Owner } from "../home/api";
import { createLoad, type Loaded, shown } from "../profiler/async";
import { type Column, type SortKey, sortRows } from "../table/rows";
import { Table } from "../table/Table";
import { FilterChip } from "../ui/FilterChip";
import { uniqueId } from "../ui/focus";
import { EmptyState, ErrorState, LoadingState } from "../ui/States";
import { useFormFactor } from "../ui/viewport";
import { filters, type Filter, int, oneOf, text } from "../url";
import { useQuery } from "../useQuery";
import {
  ago,
  CAPABILITIES,
  CAPABILITY_LABEL,
  type Capability,
  ENVIRONMENT,
  fetchFleetMachines,
  fetchFleetOverview,
  type Look,
  type Machine,
  type MachineState,
  type OwnedMachine,
  STATE_LABEL,
  STATES,
} from "./api";
import { CapabilityBadges, StateBadge } from "./parts";

import styles from "./machines.module.css";

const SCHEMA = {
  state: oneOf(["any", ...STATES], "any"),
  cap: oneOf(["", ...CAPABILITIES], ""),
  env: text(),
  tag: filters(),
  key: int(0),
  sort: filters(),
};

/** Services answers at most 500 a page; past this many the page asks for a narrower search. */
const PAGE = 500;
const MOST = 5_000;
/** How often the list and counts are asked again, so machines coming and going show up. */
const REFRESH_MS = 10_000;

const tagText = (machine: Machine) =>
  Object.entries(machine.tags)
    .filter(([key]) => key !== ENVIRONMENT)
    .map(([key, value]) => `${key}=${value}`)
    .join(", ");

const capabilityText = (machine: Machine) =>
  machine.capabilities === null
    ? "unknown"
    : CAPABILITIES.filter((each) => machine.capabilities?.includes(each))
        .map((each) => CAPABILITY_LABEL[each])
        .join(" ") || "none";

const whereText = (machine: Machine) =>
  [machine.region, machine.node === null ? null : `node ${machine.node}`]
    .filter((each) => each !== null)
    .join(", ");

/** A failed load's error, boxed so Show can test it even when the error is falsy. */
const failure = <T,>(state: Loaded<T>) => (state.kind === "error" ? { error: state.error } : null);

const toSort = (pairs: readonly Filter[]): SortKey[] =>
  pairs.flatMap((pair) =>
    pair.value === "asc" || pair.value === "desc" ? [{ column: pair.key, dir: pair.value }] : [],
  );

// A 404 must replace the last successful load, even while the next poll is pending.
async function accessible<T>(request: Promise<T>) {
  try {
    return await request;
  } catch (error) {
    if (isStatus(error, 404)) {
      return;
    }
    throw error;
  }
}

export function Fleet(props: { owners: readonly Owner[]; search: string }) {
  const [query, setQuery] = useQuery(SCHEMA);
  const navigate = useNavigate();
  const factor = useFormFactor();
  const [tick, setTick] = createSignal(0);
  onSettled(() => {
    const timer = setInterval(() => setTick((count) => count + 1), REFRESH_MS);
    return () => clearInterval(timer);
  });

  const look = createMemo((): Omit<Look, "org"> => ({
    q: props.search.trim(),
    state: query().state,
    capability: query().cap === "" ? null : (query().cap as Capability),
    environment: query().env === "" ? null : query().env,
    tags: query()
      .tag.map((each) => `${each.key}=${each.value}`)
      .join(","),
    key: query().key === 0 ? null : query().key,
    after: null,
    limit: PAGE,
  }));
  const overview = createLoad(
    () => ({ owners: props.owners, tick: tick() }),
    (key) => accessible(fetchFleetOverview(key.owners)),
  );
  const list = createLoad(
    () => ({ owners: props.owners, look: look(), tick: tick() }),
    (key, signal) => accessible(fetchFleetMachines(key.owners, key.look, MOST, signal)),
  );
  const gone = () => shown(overview()) === undefined || shown(list()) === undefined;
  const filtered = () =>
    look().q !== "" ||
    query().state !== "any" ||
    query().cap !== "" ||
    query().env !== "" ||
    query().tag.length > 0 ||
    query().key !== 0;

  const columns: Column<OwnedMachine>[] = [
    {
      id: "host",
      label: "Host",
      value: (row) => row.hostname,
      href: (row) => `/app/machines/${row.id}`,
      width: "minmax(160px, 2fr)",
    },
    { id: "owner", label: "Owner", value: (row) => row.owner, width: "minmax(160px, 1fr)" },
    { id: "status", label: "Status", value: (row) => STATE_LABEL[row.state], width: "90px" },
    {
      id: "env",
      label: "Environment",
      value: (row) => row.tags[ENVIRONMENT] ?? null,
      width: "minmax(120px, 1fr)",
    },
    { id: "tags", label: "Tags", value: tagText, width: "minmax(140px, 2fr)" },
    { id: "ip", label: "IP", value: (row) => row.primary_ip, width: "minmax(136px, 1fr)" },
    { id: "where", label: "Region / node", value: whereText, width: "minmax(120px, 1fr)" },
    { id: "caps", label: "Capabilities", value: capabilityText, width: "minmax(150px, 1fr)" },
    { id: "version", label: "Version", value: (row) => row.agent_version, width: "90px" },
    {
      id: "seen",
      label: "Last seen",
      value: (row) => row.last_seen_at,
      format: (value) => ago(Number(value), Date.now()),
      align: "end",
      width: "144px",
    },
  ];

  return (
    <>
      <Show
        when={!gone() && shown(overview())}
        fallback={
          gone() ? (
            <EmptyState title="You are not in this organization">
              It may have been deleted, or you may have left it.{" "}
              <a href="/app/machines">See your own machines</a>.
            </EmptyState>
          ) : (
            <Show when={failure(overview())} fallback={<LoadingState label="Loading the fleet…" />}>
              {(failed) => <ErrorState title="Could not load the fleet" error={failed().error} />}
            </Show>
          )
        }
      >
        {(found) => (
          <Filters
            overview={found()}
            state={query().state}
            capability={query().cap}
            env={query().env}
            tags={query().tag}
            keyId={query().key}
            onState={(state) => setQuery({ state })}
            onCapability={(cap) => setQuery({ cap })}
            onEnv={(env) => setQuery({ env })}
            onTags={(tag) => setQuery({ tag })}
            onClearKey={() => setQuery({ key: 0 })}
          />
        )}
      </Show>
      <Show when={!gone() && failure(list())}>
        {(failed) => <ErrorState title="Could not load machines" error={failed().error} />}
      </Show>
      <Show
        when={!gone() && shown(list())}
        fallback={
          <Show when={!gone() && list().kind === "loading"}>
            <LoadingState label="Loading machines…" />
          </Show>
        }
      >
        {(found) => (
          <Show
            when={found().machines.length > 0}
            fallback={
              filtered() ? (
                <EmptyState title="No machines match">
                  Try a shorter search or fewer filters.
                </EmptyState>
              ) : (
                <EmptyState title="No machines yet">
                  <a href="/app/machines/add">Add a machine</a> to see it here.
                </EmptyState>
              )
            }
          >
            <Show when={found().more}>
              <p class={styles.muted} role="status">
                Showing the first {MOST.toLocaleString()} machines. Search or filter to find the
                rest.
              </p>
            </Show>
            <Show
              when={factor() === "phone"}
              fallback={
                <div
                  class={styles.table}
                  style={{
                    "--table-height": `${Math.min(520, Math.max(120, found().machines.length * 36 + 88))}px`,
                  }}
                >
                  <Table
                    label="Machines"
                    rows={found().machines}
                    columns={columns}
                    sort={toSort(query().sort)}
                    onSort={(keys) =>
                      setQuery({ sort: keys.map((key) => ({ key: key.column, value: key.dir })) })
                    }
                    onActivate={(row) => navigate(`/app/machines/${row.id}`)}
                    exportName="machines"
                  />
                </div>
              }
            >
              <Cards machines={found().machines} columns={columns} sort={toSort(query().sort)} />
            </Show>
          </Show>
        )}
      </Show>
    </>
  );
}

function Filters(props: {
  overview: Awaited<ReturnType<typeof fetchFleetOverview>>;
  state: MachineState | "any";
  capability: Capability | "";
  env: string;
  tags: readonly Filter[];
  keyId: number;
  onState: (state: MachineState | "any") => void;
  onCapability: (capability: Capability | "") => void;
  onEnv: (env: string) => void;
  onTags: (tags: Filter[]) => void;
  onClearKey: () => void;
}) {
  const total = () =>
    props.overview.total.live +
    props.overview.total.quiet +
    props.overview.total.stopped +
    props.overview.total.revoked;
  const tagChoices = () =>
    props.overview.tags.filter(
      (tag) => !props.tags.some((each) => `${each.key}=${each.value}` === tag),
    );
  const tagId = uniqueId("tag");
  const envId = uniqueId("env");
  return (
    <>
      <Show when={!props.overview.agents_on}>
        <p class={styles.muted} role="status">
          This server is not accepting agents, so no machine can enroll or report in.
        </p>
      </Show>
      <ul class={styles.counts} aria-label="Status">
        <li>
          <button
            type="button"
            class={styles.count}
            aria-pressed={props.state === "any" ? "true" : "false"}
            onClick={() => props.onState("any")}
          >
            <strong>{total()}</strong> All
          </button>
        </li>
        <For each={STATES}>
          {(state) => (
            <li>
              <button
                type="button"
                class={styles.count}
                aria-pressed={props.state === state ? "true" : "false"}
                onClick={() => props.onState(props.state === state ? "any" : state)}
              >
                <strong>{props.overview.total[state]}</strong>
                <StateBadge state={state} />
              </button>
            </li>
          )}
        </For>
      </ul>
      <div class={styles.chips} role="group" aria-label="Capability">
        <span class={styles.chipsLabel}>Can record with</span>
        <For each={CAPABILITIES}>
          {(capability) => (
            <FilterChip
              name="capability"
              value={CAPABILITY_LABEL[capability]}
              hideName
              active={props.capability === capability}
              onToggle={() => props.onCapability(props.capability === capability ? "" : capability)}
            />
          )}
        </For>
      </div>
      <div class={styles.toolbar}>
        <span class={styles.field}>
          <label for={envId}>Environment</label>
          <select
            id={envId}
            class={styles.select}
            onChange={(event) => props.onEnv(event.currentTarget.value)}
          >
            <option value="" selected={props.env === ""}>
              Any
            </option>
            <For
              each={
                props.env === "" || props.overview.environments.includes(props.env)
                  ? props.overview.environments
                  : [props.env, ...props.overview.environments]
              }
            >
              {(env) => (
                <option value={env} selected={env === props.env}>
                  {env}
                </option>
              )}
            </For>
          </select>
        </span>
        <Show when={tagChoices().length > 0}>
          <span class={styles.field}>
            <label for={tagId}>Add tag filter</label>
            <select
              id={tagId}
              class={styles.select}
              onChange={(event) => {
                const picked = event.currentTarget.value;
                const at = picked.indexOf("=");
                event.currentTarget.value = "";
                if (at > 0) {
                  props.onTags([
                    ...props.tags.filter((each) => each.key !== picked.slice(0, at)),
                    { key: picked.slice(0, at), value: picked.slice(at + 1) },
                  ]);
                }
              }}
            >
              <option value="">Pick a tag</option>
              <For each={tagChoices()}>{(choice) => <option value={choice}>{choice}</option>}</For>
            </select>
          </span>
        </Show>
      </div>
      <Show when={props.tags.length > 0 || props.keyId !== 0}>
        <div class={styles.chips} role="group" aria-label="Filters">
          <For each={props.tags}>
            {(each, index) => (
              <FilterChip
                name={each.key}
                value={each.value}
                onRemove={() => props.onTags(props.tags.filter((_, at) => at !== index()))}
              />
            )}
          </For>
          <Show when={props.keyId !== 0}>
            <FilterChip name="key" value={String(props.keyId)} onRemove={props.onClearKey} />
          </Show>
        </div>
      </Show>
    </>
  );
}

function Cards(props: {
  machines: readonly OwnedMachine[];
  columns: readonly Column<OwnedMachine>[];
  sort: readonly SortKey[];
}) {
  const sorted = createMemo(() =>
    Array.from(
      sortRows(props.machines, props.columns, props.sort),
      (index) => props.machines[index],
    ).filter((row) => row !== undefined),
  );
  return (
    <ul class={styles.list} aria-label="Machines">
      <For each={sorted()}>
        {(machine) => (
          <li class={styles.row}>
            <span class={styles.grow}>
              <a href={`/app/machines/${machine.id}`}>{machine.hostname}</a>
              <span class={styles.muted}>Owner: {machine.owner}</span>
              <span class={styles.muted}>
                {[
                  machine.tags[ENVIRONMENT],
                  tagText(machine),
                  machine.primary_ip,
                  whereText(machine),
                ]
                  .filter((each) => each !== undefined && each !== null && each !== "")
                  .join(" · ")}
              </span>
              <CapabilityBadges capabilities={machine.capabilities ?? undefined} />
            </span>
            <StateBadge state={machine.state} />
          </li>
        )}
      </For>
    </ul>
  );
}
