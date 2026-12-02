import { createSignal, For, Show } from "solid-js";

import { useRuntime } from "../runtime";
import { Button } from "../ui/Button";
import { FilterChip } from "../ui/FilterChip";
import { filters, type TimeRange, timeRange } from "../url";
import { useQuery } from "../useQuery";
import { AppPage } from "./Placeholder";

import styles from "./pages.module.css";

const RANGES: readonly { label: string; seconds: number }[] = [
  { label: "Last 15 minutes", seconds: 900 },
  { label: "Last hour", seconds: 3_600 },
  { label: "Last 6 hours", seconds: 21_600 },
  { label: "Last day", seconds: 86_400 },
];

const SCHEMA = {
  range: timeRange({ kind: "relative", seconds: 3_600 }),
  filter: filters(),
};

const isPreset = (range: TimeRange) =>
  range.kind === "relative" && RANGES.some((each) => each.seconds === range.seconds);

const selectValue = (range: TimeRange) =>
  range.kind === "relative" ? String(range.seconds) : "custom";

const describe = (range: TimeRange) =>
  range.kind === "relative"
    ? (RANGES.find((each) => each.seconds === range.seconds)?.label ??
      `Last ${SCHEMA.range.format(range)}`)
    : `${new Date(range.startMs).toISOString()} to ${new Date(range.endMs).toISOString()}`;

/** The Profiler hub. Local mode has no fleet, only captures opened from disk. */
export function ProfilerHub() {
  const runtime = useRuntime();
  return runtime.mode === "local" ? (
    <AppPage title="Profiler">
      <p class={styles.note}>
        <a href="/app/profiler/local">Open a .usprof capture</a> to explore it, or two to compare
        them. Captures open in this browser.
      </p>
    </AppPage>
  ) : (
    <FleetHub />
  );
}

/**
 * The cloud Profiler hub. Its scope bar is the first page state that lives in the URL: the time
 * range and filters survive reloads, Back, and copied links. Epic 9 adds the fleet data under it.
 */
function FleetHub() {
  const [query, setQuery] = useQuery(SCHEMA);
  const [draft, setDraft] = createSignal("");

  const addFilter = (event: SubmitEvent) => {
    event.preventDefault();
    const [key, ...rest] = draft().split("=");
    const value = rest.join("=").trim();
    if (key?.trim() && value) {
      setQuery({ filter: [...query().filter, { key: key.trim(), value }] });
      setDraft("");
    }
  };

  return (
    <AppPage title="Profiler">
      <form class={styles.scope} aria-label="Scope" onSubmit={addFilter}>
        <label class={styles.field}>
          Time range
          <select
            value={selectValue(query().range)}
            onChange={(event) => {
              const seconds = Number(event.currentTarget.value);
              if (Number.isInteger(seconds) && seconds > 0) {
                setQuery({ range: { kind: "relative", seconds } });
              }
            }}
          >
            <For each={RANGES}>
              {(range) => <option value={String(range.seconds)}>{range.label}</option>}
            </For>
            <Show when={!isPreset(query().range)}>
              <option value={selectValue(query().range)}>{describe(query().range)}</option>
            </Show>
          </select>
        </label>
        <For each={query().filter}>
          {(each, index) => (
            <FilterChip
              name={each.key}
              value={each.value}
              onRemove={() =>
                setQuery({ filter: query().filter.filter((_, at) => at !== index()) })
              }
            />
          )}
        </For>
        <label class={styles.field}>
          <span class="visually-hidden">New filter</span>
          <input
            type="text"
            placeholder="key=value"
            value={draft()}
            onInput={(event) => setDraft(event.currentTarget.value)}
          />
        </label>
        <Button type="submit">Add filter</Button>
      </form>
      <p class={styles.note} aria-live="polite">
        Showing {describe(query().range)}
        {query().filter.length > 0
          ? ` where ${query()
              .filter.map((each) => `${each.key}=${each.value}`)
              .join(" and ")}`
          : ""}
        .
      </p>
      <p class={styles.note}>Fleet dashboards, sessions, and captures arrive in epics 5 and 9.</p>
    </AppPage>
  );
}
