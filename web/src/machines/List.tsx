import { useNavigate } from "@solidjs/router";
import { createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { isStatus } from "../auth/errors";
import { createLoad, type Loaded, shown } from "../profiler/async";
import type { Column, SortKey } from "../table/rows";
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
  fetchMachines,
  fetchOverview,
  type Look,
  type Machine,
  type MachineState,
  type Overview,
  STATE_LABEL,
  STATES,
} from "./api";
import {
  CapabilityBadges,
  MachinesFrame,
  OwnerSelect,
  ownerOf,
  StateBadge,
  useOrgs,
} from "./parts";

import styles from "./machines.module.css";

const SCHEMA = {
  /** 0 is the person's own machines. */
  owner: int(0),
  q: text(),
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

/** Follows services' cursor page by page; each page needs the one before it. */
async function everyPage(
  look: Look,
  machines: Machine[] = [],
): Promise<{ machines: Machine[]; more: boolean }> {
  const page = await fetchMachines(look);
  machines.push(...page.machines);
  if (page.next === null || machines.length >= MOST) {
    return { machines, more: page.next !== null };
  }
  return everyPage({ ...look, after: page.next }, machines);
}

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

/** /app/machines: every enrolled agent, its health, and filters that live in the URL. */
export function MachinesPage() {
  return (
    <MachinesFrame title="Machines">
      <Fleet />
    </MachinesFrame>
  );
}

function Fleet() {
  const [query, setQuery] = useQuery(SCHEMA);
  const navigate = useNavigate();
  const orgs = useOrgs();
  const factor = useFormFactor();
  const [tick, setTick] = createSignal(0);
  onSettled(() => {
    const timer = setInterval(() => setTick((count) => count + 1), REFRESH_MS);
    return () => clearInterval(timer);
  });

  const org = () => ownerOf(query().owner);
  const look = createMemo((): Look => ({
    org: org(),
    q: query().q,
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
    () => ({ org: org(), tick: tick() }),
    (key) => fetchOverview(key.org),
  );
  const list = createLoad(
    () => ({ look: look(), tick: tick() }),
    (key) => everyPage(key.look),
  );
  const filtered = () =>
    query().q.trim() !== "" ||
    query().state !== "any" ||
    query().cap !== "" ||
    query().env !== "" ||
    query().tag.length > 0 ||
    query().key !== 0;

  const columns: Column<Machine>[] = [
    {
      id: "host",
      label: "Host",
      value: (row) => row.hostname,
      href: (row) => `/app/machines/${row.id}`,
      width: "minmax(160px, 2fr)",
    },
    { id: "status", label: "Status", value: (row) => STATE_LABEL[row.state], width: "90px" },
    {
      id: "env",
      label: "Environment",
      value: (row) => row.tags[ENVIRONMENT] ?? null,
      width: "minmax(100px, 1fr)",
    },
    { id: "tags", label: "Tags", value: tagText, width: "minmax(140px, 2fr)" },
    { id: "ip", label: "IP", value: (row) => row.primary_ip, width: "minmax(110px, 1fr)" },
    { id: "where", label: "Region / node", value: whereText, width: "minmax(120px, 1fr)" },
    { id: "caps", label: "Capabilities", value: capabilityText, width: "minmax(150px, 1fr)" },
    { id: "version", label: "Version", value: (row) => row.agent_version, width: "90px" },
    {
      id: "seen",
      label: "Last seen",
      value: (row) => row.last_seen_at,
      format: (value) => ago(Number(value), Date.now()),
      align: "end",
      width: "120px",
    },
  ];

  return (
    <>
      <div class={styles.toolbar}>
        <OwnerSelect
          orgs={orgs()}
          value={org()}
          onChange={(next) =>
            // Tags, environments, and keys belong to the old owner, so they go too.
            setQuery({ owner: next ?? 0, env: "", tag: [], key: 0 })
          }
        />
        <Search value={query().q} onInput={(q) => setQuery({ q }, { replace: true })} />
      </div>
      <Show
        when={shown(overview())}
        fallback={
          <Show when={failure(overview())} fallback={<LoadingState label="Loading the fleet…" />}>
            {(failed) =>
              isStatus(failed().error, 404) ? (
                <EmptyState title="You are not in this organization">
                  It may have been deleted, or you may have left it.{" "}
                  <a href="/app/machines">See your own machines</a>.
                </EmptyState>
              ) : (
                <ErrorState title="Could not load the fleet" error={failed().error} />
              )
            }
          </Show>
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
      <Show when={!isStatus(failure(overview())?.error, 404) && failure(list())}>
        {(failed) => <ErrorState title="Could not load machines" error={failed().error} />}
      </Show>
      <Show
        when={!isStatus(failure(overview())?.error, 404) && shown(list())}
        fallback={
          <Show when={list().kind === "loading"}>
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
                <div class={styles.table}>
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
              <Cards machines={found().machines} />
            </Show>
          </Show>
        )}
      </Show>
    </>
  );
}

function Search(props: { value: string; onInput: (value: string) => void }) {
  const id = uniqueId("search");
  return (
    <span class={styles.search}>
      <label for={id}>Search</label>
      <input
        id={id}
        type="search"
        class={styles.input}
        placeholder="Host, IP, MAC, instance, region, or node"
        value={props.value}
        spellcheck={false}
        autocomplete="off"
        onInput={(event) => props.onInput(event.currentTarget.value)}
      />
    </span>
  );
}

const COUNTED: readonly MachineState[] = ["live", "quiet", "stopped", "revoked"];

function Filters(props: {
  overview: Overview;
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
    Object.entries(props.overview.tags).flatMap(([key, values]) =>
      values
        .filter((value) => !props.tags.some((each) => each.key === key && each.value === value))
        .map((value) => `${key}=${value}`),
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
        <For each={COUNTED}>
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

/** Phones get one card per machine; a nine-column table would only scroll sideways. */
function Cards(props: { machines: readonly Machine[] }) {
  return (
    <ul class={styles.list} aria-label="Machines">
      <For each={props.machines}>
        {(machine) => (
          <li class={styles.row}>
            <span class={styles.grow}>
              <a href={`/app/machines/${machine.id}`}>{machine.hostname}</a>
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
