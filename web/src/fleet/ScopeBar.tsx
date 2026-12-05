import { createSignal, For, Show } from "solid-js";

import { Button } from "../ui/Button";
import { FilterChip } from "../ui/FilterChip";
import { aria, uniqueId } from "../ui/focus";
import { Popover } from "../ui/Popover";
import { useFormFactor } from "../ui/viewport";
import type { Filter, TimeRange } from "../url";
import type { FleetDimensions } from "./model";
import { SCOPE, type Compare, type Scope } from "./scope";

import styles from "./fleet.module.css";

const RANGES: readonly { label: string; seconds: number }[] = [
  { label: "Last 15 minutes", seconds: 900 },
  { label: "Last hour", seconds: 3_600 },
  { label: "Last 6 hours", seconds: 21_600 },
  { label: "Last day", seconds: 86_400 },
  { label: "Last 7 days", seconds: 604_800 },
];

const COMPARES: readonly { label: string; value: Compare }[] = [
  { label: "Off", value: { kind: "none" } },
  { label: "Previous version", value: { kind: "previous_version" } },
  { label: "Rest of the fleet", value: { kind: "rest_of_group" } },
  { label: "1 hour earlier", value: { kind: "shift", seconds: 3_600 } },
  { label: "1 day earlier", value: { kind: "shift", seconds: 86_400 } },
  { label: "1 week earlier", value: { kind: "shift", seconds: 604_800 } },
  { label: "Custom baseline", value: { kind: "custom" } },
];

/** The function filter's place in the dimension picker; no dimension has this name. */
const FN = "fn:";

const stamp = (ms: number) => `${new Date(ms).toISOString().slice(0, 19).replace("T", " ")} UTC`;

export function describeRange(range: TimeRange): string {
  return range.kind === "relative"
    ? (RANGES.find((each) => each.seconds === range.seconds)?.label ??
        `Last ${SCOPE.range.format(range)}`)
    : `${stamp(range.startMs)} to ${stamp(range.endMs)}`;
}

function describeCompare(scope: Scope): string {
  const cmp = scope.cmp;
  const known = COMPARES.find((each) => SCOPE.cmp.equal(each.value, cmp));
  if (cmp.kind === "shift" && !known) {
    return `${SCOPE.range.format({ kind: "relative", seconds: cmp.seconds })} earlier`;
  }
  return known?.label ?? "Off";
}

/** Why a comparison came back with nothing to compare against. */
export function noBaselineWhy(cmp: Compare): string {
  switch (cmp.kind) {
    case "previous_version": {
      return "No earlier version in this window to compare against";
    }
    case "rest_of_group": {
      return "No rest of the fleet to compare against";
    }
    default: {
      return "No baseline to compare against";
    }
  }
}

/** Filters by dimension in the order first added. Services matches any value of a dimension. */
function byKey(list: readonly Filter[]): [string, string[]][] {
  const out = new Map<string, string[]>();
  for (const each of list) {
    out.set(each.key, [...(out.get(each.key) ?? []), each.value]);
  }
  return [...out];
}

const said = (list: readonly Filter[]) =>
  byKey(list).map(([key, values]) => `${key}=${values.join(" or ")}`);

/** The scope in one sentence, for screen readers and the empty state. */
export function describeScope(scope: Scope): string {
  const where = [...said(scope.filter), ...(scope.fn === "" ? [] : [`stacks through ${scope.fn}`])];
  const compared = scope.cmp.kind === "none" ? "" : `, compared with ${describeCompare(scope)}`;
  return `${describeRange(scope.range)}${where.length > 0 ? ` where ${where.join(" and ")}` : ""}${compared}`;
}

const PRIORITY_DIMENSIONS = [
  "service.name",
  "microscope.project",
  "host.name",
  "deployment.environment",
  "service.version",
  "process.name",
];

function dimensionRank(key: string): number {
  const idx = PRIORITY_DIMENSIONS.indexOf(key);
  return idx === -1 ? PRIORITY_DIMENSIONS.length : idx;
}

/** Every dimension services has seen in the window, with its values. */
function choicesOf(dimensions: FleetDimensions | null): [string, string[]][] {
  const merged = new Map<string, Set<string>>();
  for (const source of [dimensions?.indexed ?? {}, dimensions?.adhoc ?? {}]) {
    for (const [key, values] of Object.entries(source)) {
      const into = merged.get(key) ?? new Set<string>();
      for (const value of values) {
        into.add(value);
      }
      merged.set(key, into);
    }
  }
  return [...merged.entries()]
    .map(([key, values]): [string, string[]] => [key, [...values].toSorted()])
    .toSorted(([a], [b]) => dimensionRank(a) - dimensionRank(b) || a.localeCompare(b));
}

/** Closes the popover a control sits in and gives focus back to its button. */
function closePopover(inside: Element) {
  const panel = inside.closest<HTMLElement>("[popover]");
  if (panel) {
    panel.hidePopover();
    document.querySelector<HTMLElement>(`[aria-controls="${panel.id}"]`)?.focus();
  }
}

/** A popover form that adds one dimension filter, or the fn: stack filter. */
function AddFilter(props: {
  label: string;
  title: string;
  dimensions: FleetDimensions | null;
  withFn: boolean;
  onAdd: (key: string, value: string) => void;
}) {
  const dimensionId = uniqueId("dimension");
  const valueId = uniqueId("value");
  const listId = uniqueId("values");
  const choices = () => choicesOf(props.dimensions);
  const [picked, setPicked] = createSignal("");
  const [value, setValue] = createSignal("");
  const dimension = () => picked() || (choices()[0]?.[0] ?? (props.withFn ? FN : ""));
  const values = () => choices().find(([key]) => key === dimension())?.[1] ?? [];
  const label = (key: string, each: string) =>
    key === "service.version" ? (props.dimensions?.versions[each] ?? each) : each;

  const filteredValues = () => {
    const q = value().trim().toLowerCase();
    const all = values();
    const matched =
      q === ""
        ? all
        : all.filter(
            (each) =>
              each.toLowerCase().includes(q) || label(dimension(), each).toLowerCase().includes(q),
          );
    return matched.slice(0, 12);
  };

  const applyValue = (chosen: string, inside: Element) => {
    const key = dimension().trim();
    if (key !== "" && chosen !== "") {
      props.onAdd(key, chosen);
      setValue("");
      closePopover(inside);
    }
  };

  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    applyValue(value().trim(), event.currentTarget as HTMLFormElement);
  };

  return (
    <Popover label={props.label} title={props.title}>
      <form class={styles.form} onSubmit={submit}>
        <label for={dimensionId}>Dimension</label>
        <select
          id={dimensionId}
          onChange={(event) => {
            setPicked(event.currentTarget.value);
            setValue("");
          }}
        >
          <For each={choices()}>
            {([key]) => (
              <option value={key} selected={key === dimension()}>
                {key}
              </option>
            )}
          </For>
          <Show when={props.withFn}>
            <option value={FN} selected={dimension() === FN}>
              fn: stacks through a function
            </option>
          </Show>
        </select>
        <label for={valueId}>{dimension() === FN ? "Function" : "Value"}</label>
        <input
          id={valueId}
          type="text"
          list={listId}
          value={value()}
          placeholder={dimension() === FN ? "e.g. malloc" : "Pick or type a value"}
          autocomplete="off"
          onInput={(event) => setValue(event.currentTarget.value)}
        />
        <datalist id={listId}>
          <For each={values()}>
            {(each) => <option value={each}>{label(dimension(), each)}</option>}
          </For>
        </datalist>
        <Show when={dimension() !== FN && filteredValues().length > 0}>
          <div class={styles.suggestions} role="group" aria-label="Suggested values">
            <For each={filteredValues()}>
              {(each) => (
                <button
                  type="button"
                  class={styles.suggestion}
                  onClick={(event) => applyValue(each, event.currentTarget)}
                >
                  {label(dimension(), each)}
                </button>
              )}
            </For>
          </div>
        </Show>
        <Button type="submit" variant="primary">
          Add
        </Button>
      </form>
    </Popover>
  );
}

const rangeKey = (range: TimeRange | null) =>
  range === null ? "" : range.kind === "relative" ? String(range.seconds) : "custom";

// A removed chip takes focus with it, so focus moves to the add button beside it.
const focusAddIn = (where: () => HTMLElement | undefined) => () =>
  queueMicrotask(() => where()?.querySelector("button")?.focus());

function RangeSelect(props: {
  label: string;
  value: TimeRange | null;
  same?: string;
  onChange: (range: TimeRange | null) => void;
}) {
  const id = uniqueId("range");
  const preset = () =>
    props.value === null ||
    (props.value.kind === "relative" &&
      RANGES.some(
        (each) => props.value?.kind === "relative" && each.seconds === props.value.seconds,
      ));
  return (
    <span class={styles.field}>
      <label for={id}>{props.label}</label>
      <select
        id={id}
        onChange={(event) => {
          const raw = event.currentTarget.value;
          const seconds = Number(raw);
          if (raw === "") {
            props.onChange(null);
          } else if (Number.isInteger(seconds) && seconds > 0) {
            props.onChange({ kind: "relative", seconds });
          }
        }}
      >
        <Show when={props.same}>
          {(same) => (
            <option value="" selected={props.value === null}>
              {same()}
            </option>
          )}
        </Show>
        <For each={RANGES}>
          {(range) => (
            <option
              value={String(range.seconds)}
              selected={rangeKey(props.value) === String(range.seconds)}
            >
              {range.label}
            </option>
          )}
        </For>
        <Show when={!preset() && props.value}>
          {(range) => (
            <option value={rangeKey(range())} selected>
              {describeRange(range())}
            </option>
          )}
        </Show>
      </select>
    </span>
  );
}

function CompareSelect(props: { scope: Scope; onChange: (cmp: Compare) => void }) {
  const id = uniqueId("compare");
  const format = SCOPE.cmp.format;
  const known = () => COMPARES.some((each) => SCOPE.cmp.equal(each.value, props.scope.cmp));
  return (
    <span class={styles.field}>
      <label for={id}>Compare</label>
      <select
        id={id}
        onChange={(event) => {
          const raw = event.currentTarget.value;
          props.onChange(
            raw === "" ? { kind: "none" } : (SCOPE.cmp.parse(raw) ?? { kind: "none" }),
          );
        }}
      >
        <For each={COMPARES}>
          {(each) => (
            <option
              value={format(each.value)}
              selected={SCOPE.cmp.equal(each.value, props.scope.cmp)}
            >
              {each.label}
            </option>
          )}
        </For>
        <Show when={!known()}>
          <option value={format(props.scope.cmp)} selected>
            {describeCompare(props.scope)}
          </option>
        </Show>
      </select>
    </span>
  );
}

/** The filters as chips. Two values of one dimension sit together, joined by "or". */
function Chips(props: {
  list: readonly Filter[];
  onChange: (list: readonly Filter[]) => void;
  refocus: () => void;
}) {
  const remove = (key: string, value: string) => {
    props.onChange(props.list.filter((each) => each.key !== key || each.value !== value));
    props.refocus();
  };
  return (
    <For each={byKey(props.list)}>
      {([key, values]) => (
        <span class={styles.either}>
          <For each={values}>
            {(value, at) => (
              <>
                <Show when={at() > 0}>
                  <span class={styles.or} title={`Matches either value of ${key}`}>
                    or
                  </span>
                </Show>
                <FilterChip name={key} value={value} onRemove={() => remove(key, value)} />
              </>
            )}
          </For>
        </span>
      )}
    </For>
  );
}

const added = (list: readonly Filter[], key: string, value: string) =>
  list.some((each) => each.key === key && each.value === value) ? list : [...list, { key, value }];

/**
 * What the workspace shows: time window, dimension filters, the fn: stack filter, and the
 * baseline it is compared against. Every change is a URL change, so Back undoes it.
 */
export function ScopeBar(props: {
  scope: Scope;
  dimensions: FleetDimensions | null;
  /** Services answered a comparison without a baseline, such as when there is one version. */
  noBaseline?: boolean;
  set: (next: Partial<Scope>) => void;
}) {
  let adds: HTMLSpanElement | undefined;
  let baseAdds: HTMLSpanElement | undefined;
  const refocus = focusAddIn(() => adds);
  const refocusBase = focusAddIn(() => baseAdds);
  // On a phone the scope folds into one line, so the panes keep the screen.
  const form = useFormFactor();
  const [unfolded, setUnfolded] = createSignal(false);
  const folded = () => form() === "phone" && !unfolded();
  const scopeId = uniqueId("scope");
  const count = () => props.scope.filter.length + (props.scope.fn === "" ? 0 : 1);

  return (
    <>
      <Show when={form() === "phone"}>
        <button
          type="button"
          class={styles.fold}
          aria-expanded={aria(!folded())}
          aria-controls={scopeId}
          onClick={() => setUnfolded(!unfolded())}
        >
          <span class="visually-hidden">Scope: </span>
          {describeRange(props.scope.range)}
          {count() > 0 ? ` · ${count() === 1 ? "1 filter" : `${count()} filters`}` : ""}
          {props.scope.cmp.kind === "none" ? "" : " · compared"}
        </button>
      </Show>
      <div
        id={scopeId}
        class={styles.scope}
        role="group"
        aria-label="Fleet scope"
        hidden={folded()}
      >
        <RangeSelect
          label="Time range"
          value={props.scope.range}
          onChange={(range) => props.set({ range: range ?? SCOPE.range.fallback })}
        />
        <Chips
          list={props.scope.filter}
          onChange={(filter) => props.set({ filter })}
          refocus={refocus}
        />
        <Show when={props.scope.fn !== ""}>
          <FilterChip
            name="fn"
            value={props.scope.fn}
            onRemove={() => {
              props.set({ fn: "" });
              refocus();
            }}
          />
        </Show>
        <span
          ref={(element) => {
            adds = element;
          }}
        >
          <AddFilter
            label="+ Filter"
            title="Add a filter"
            dimensions={props.dimensions}
            withFn
            onAdd={(key, value) =>
              key === FN
                ? props.set({ fn: value })
                : props.set({ filter: added(props.scope.filter, key, value) })
            }
          />
        </span>
        <CompareSelect
          scope={props.scope}
          onChange={(cmp) =>
            // A baseline's own filters and window mean nothing once it is not custom.
            props.set(cmp.kind === "custom" ? { cmp } : { cmp, base: [], baseRange: null })
          }
        />
        <Show when={props.noBaseline && props.scope.cmp.kind !== "none"}>
          <span class={styles.hint} role="status" data-no-baseline>
            {noBaselineWhy(props.scope.cmp)}
          </span>
        </Show>
      </div>
      <Show when={props.scope.cmp.kind === "custom" && !folded()}>
        <div class={styles.scope} role="group" aria-label="Baseline">
          <RangeSelect
            label="Baseline window"
            value={props.scope.baseRange}
            same="Same window"
            onChange={(baseRange) => props.set({ baseRange })}
          />
          <Chips
            list={props.scope.base}
            onChange={(base) => props.set({ base })}
            refocus={refocusBase}
          />
          <span
            ref={(element) => {
              baseAdds = element;
            }}
          >
            <AddFilter
              label="+ Baseline filter"
              title="Add a baseline filter"
              dimensions={props.dimensions}
              withFn={false}
              onAdd={(key, value) => props.set({ base: added(props.scope.base, key, value) })}
            />
          </span>
          <Show when={props.scope.base.length === 0}>
            <span class={styles.hint}>Same filters as the scope</span>
          </Show>
        </div>
      </Show>
      <p class="visually-hidden" aria-live="polite">
        Showing {describeScope(props.scope)}.
      </p>
    </>
  );
}
