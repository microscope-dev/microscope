import { createMemo, createSignal, For, Show } from "solid-js";

import { aria } from "../../ui/focus";
import { Popover } from "../../ui/Popover";
import { Segmented } from "../../ui/Segmented";
import { type Filters, filtering, NO_FILTERS } from "./filter";
import type { Service, Trace } from "./model";

import styles from "./trace.module.css";

export type View = "waterfall" | "logs";

function percent(share: number): string {
  if (share >= 0.005) return `${Math.round(share * 100)}%`;
  return share > 0 ? "<1%" : "";
}

/** Moves between the options and the search box above them. */
function step(panel: HTMLElement, event: KeyboardEvent) {
  if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
  event.preventDefault();
  const stops = [...panel.querySelectorAll<HTMLElement>("input, button")];
  const at = stops.findIndex((stop) => stop === document.activeElement);
  stops[at + (event.key === "ArrowDown" ? 1 : -1)]?.focus();
}

function Services(props: {
  services: readonly Service[];
  chosen: ReadonlySet<string>;
  choose: (services: ReadonlySet<string>) => void;
}) {
  const [search, setSearch] = createSignal("");
  const found = createMemo(() => {
    const text = search().trim().toLowerCase();
    return props.services.filter(({ name }) => name.toLowerCase().includes(text));
  });
  const largest = () => props.services[0]?.share || 1;
  const only = () =>
    props.chosen.size === 1 ? props.services.find(({ name }) => props.chosen.has(name)) : undefined;
  const value = () => {
    if (props.chosen.size === 0) return "All";
    return only()?.name ?? `${props.chosen.size} selected`;
  };
  const toggle = (name: string) => {
    const next = new Set(props.chosen);
    if (!next.delete(name)) next.add(name);
    props.choose(next);
  };
  return (
    <Popover
      title="Filter by service"
      ariaLabel={`Service ${value()}`}
      triggerClass={props.chosen.size > 0 ? styles.active : undefined}
      panelClass={styles.services}
      panel={(panel) => panel.addEventListener("keydown", (event) => step(panel, event))}
      onToggle={() => setSearch("")}
      label={
        <>
          <span class={styles.muted}>Service</span>{" "}
          <Show when={only()}>
            {(service) => <i class={styles.square} style={{ background: service().color }} />}
          </Show>
          <span class={styles.value}>{value()}</span>
          <svg width="15" height="15" viewBox="0 0 24 24" aria-hidden="true">
            <path d="m6 9 6 6 6-6" stroke="currentColor" stroke-width="2" fill="none" />
          </svg>
        </>
      }
    >
      <>
        <input
          type="search"
          aria-label="Find service"
          placeholder="Find service…"
          autocomplete="off"
          value={search()}
          onInput={(event) => setSearch(event.currentTarget.value)}
          onKeyDown={(event) => {
            const [first] = found();
            if (event.key === "Enter" && !event.isComposing && search().trim() && first) {
              event.preventDefault();
              toggle(first.name);
            }
          }}
        />
        <div class={[styles.option, styles.heading]} aria-hidden="true">
          <span />
          <span />
          <span>Service</span>
          <span>Spans</span>
          <span>Errors</span>
          <span>Critical path</span>
        </div>
        <div class={styles.options}>
          <Show when={!search().trim()}>
            <button
              type="button"
              class={styles.option}
              aria-pressed={aria(props.chosen.size === 0)}
              onClick={() => props.choose(new Set())}
            >
              <span aria-hidden="true">{props.chosen.size === 0 ? "✓" : ""}</span>
              <span />
              <span>All</span>
            </button>
          </Show>
          <For each={found()} fallback={<div class={styles.none}>No matches</div>}>
            {(service) => (
              <button
                type="button"
                class={styles.option}
                aria-label={service.name}
                aria-pressed={aria(props.chosen.has(service.name))}
                onClick={() => toggle(service.name)}
              >
                <span aria-hidden="true">{props.chosen.has(service.name) ? "✓" : ""}</span>
                <i class={styles.square} style={{ background: service.color }} />
                <span class={styles.cut}>{service.name}</span>
                <span>{service.spans.toLocaleString("en-US")}</span>
                <span class={styles.bad}>{service.errors || ""}</span>
                <span class={styles.share}>
                  <i
                    style={{
                      width: `${(100 * service.share) / largest()}%`,
                      background: service.color,
                    }}
                  />
                </span>
                <span>{percent(service.share)}</span>
              </button>
            )}
          </For>
        </div>
      </>
    </Popover>
  );
}

export function Toolbar(props: {
  trace: Trace;
  view: View;
  setView: (view: View) => void;
  /** How many logs pass the filters, once they have loaded. */
  logs: number | undefined;
  filters: Filters;
  setFilters: (filters: Filters) => void;
  /** How many spans pass the filters. */
  matching: number;
}) {
  const change = (next: Partial<Filters>) => props.setFilters({ ...props.filters, ...next });
  return (
    <div class={styles.tools}>
      <Segmented
        label="View"
        value={props.view}
        options={[
          { value: "waterfall", label: "Waterfall" },
          { value: "logs", label: props.logs === undefined ? "Logs" : `Logs ${props.logs}` },
        ]}
        onChange={props.setView}
      />
      <Services
        services={props.trace.services}
        chosen={props.filters.services}
        choose={(services) => change({ services })}
      />
      <label>
        <input
          type="checkbox"
          checked={props.filters.errors}
          onChange={(event) => change({ errors: event.currentTarget.checked })}
        />
        Errors only
      </label>
      <label>
        <input
          type="checkbox"
          checked={props.filters.critical}
          onChange={(event) => change({ critical: event.currentTarget.checked })}
        />
        Critical path only
      </label>
      <Show when={filtering(props.filters)}>
        <span class={styles.muted} role="status">
          {props.matching.toLocaleString("en-US")} of{" "}
          {props.trace.spans.length.toLocaleString("en-US")}
        </span>
        <button type="button" class={styles.link} onClick={() => props.setFilters(NO_FILTERS)}>
          Clear
        </button>
      </Show>
      <input
        type="search"
        class={styles.search}
        aria-label="Find a span or value"
        placeholder="Find a span or value"
        autocomplete="off"
        value={props.filters.text}
        onInput={(event) => change({ text: event.currentTarget.value })}
      />
    </div>
  );
}
