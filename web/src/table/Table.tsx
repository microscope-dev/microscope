import { createEffect, createMemo, createSignal, For, onSettled, Repeat, Show } from "solid-js";

import { Button } from "../ui/Button";
import { uniqueId } from "../ui/focus";
import { toast } from "../ui/Toast";
import { themeVersion } from "../visualize/theme";
import { type Column, nextSort, type SortKey, sortRows, toCsv } from "./rows";

import styles from "./Table.module.css";

export interface TableProps<Row> {
  label: string;
  rows: readonly Row[];
  columns: readonly Column<Row>[];
  /** Pass with onSort to keep the sort in the URL. */
  sort?: readonly SortKey[];
  onSort?: (keys: SortKey[]) => void;
  onActivate?: (row: Row) => void;
  /** File name for Export CSV, without the extension. */
  exportName?: string;
}

/** Rows drawn beyond each edge of the viewport, so fast scrolling never shows a gap. */
const OVERSCAN = 8;

const textOf = <Row,>(column: Column<Row>, row: Row) => {
  const value = column.value(row);
  return column.format ? column.format(value, row) : value === null ? "" : String(value);
};

/**
 * A virtualized table with fixed row heights: only the rows on screen are in the DOM, so 100k
 * rows scroll like 100. Headers stay put; click one to sort, Shift+click to add a sort key.
 * Arrows, Page Up/Down, Home, and End move the active row, Shift extends a selection, Ctrl+A
 * selects all, Ctrl+C copies the selection as CSV, and Enter opens the active row.
 */
export function Table<Row>(props: TableProps<Row>) {
  const id = uniqueId("table");
  // Callers often build rows inline, as rows={functionRows(...)}; every row and cell reads them,
  // so read each prop once per update.
  const rows = createMemo(() => props.rows);
  const columns = createMemo(() => props.columns);
  const [ownSort, setOwnSort] = createSignal<readonly SortKey[]>([]);
  const keys = () => (props.onSort ? (props.sort ?? []) : ownSort());
  const order = createMemo(() => sortRows(rows(), columns(), keys()));

  const [rowHeight, setRowHeight] = createSignal(24);
  const [viewport, setViewport] = createSignal(400);
  const [scrollTop, setScrollTop] = createSignal(0);
  const [active, setActive] = createSignal(-1);
  const [anchor, setAnchor] = createSignal(-1);
  let scroller: HTMLDivElement | undefined;
  let measure: (() => void) | undefined;

  // A density switch changes --row-h without resizing the grid, so the observer misses it.
  createEffect(themeVersion, () => measure?.());

  // A shorter row list, such as after filtering, must not leave the cursor on a missing row.
  createEffect(
    () => rows().length,
    (length) => {
      setActive((at) => Math.min(at, length - 1));
      setAnchor((at) => Math.min(at, length - 1));
      // The browser clamps scrollTop to the shorter content, maybe without a scroll event.
      setScrollTop(scroller?.scrollTop ?? 0);
    },
  );

  const count = () => rows().length;
  const first = createMemo(() => Math.max(0, Math.floor(scrollTop() / rowHeight()) - OVERSCAN));
  const shown = createMemo(() =>
    Math.max(
      0,
      Math.min(count(), Math.ceil((scrollTop() + viewport()) / rowHeight()) + OVERSCAN) - first(),
    ),
  );
  const template = () =>
    columns()
      .map((column) => column.width ?? "minmax(80px, 1fr)")
      .join(" ");
  const selected = (position: number) => {
    const from = Math.min(anchor(), active());
    const to = Math.max(anchor(), active());
    return active() >= 0 && position >= from && position <= to;
  };

  onSettled(() => {
    const element = scroller;
    if (!element) {
      return;
    }
    measure = () => {
      // Row height follows the density tokens, which change at breakpoints.
      const height = Number(
        getComputedStyle(element).getPropertyValue("--row-h").replace("px", ""),
      );
      setRowHeight(Number.isFinite(height) && height > 0 ? height : 24);
      setViewport(element.clientHeight);
    };
    measure?.();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  });

  const sortBy = (column: string, add: boolean) => {
    const next = nextSort(keys(), column, add);
    if (props.onSort) {
      props.onSort(next);
    } else {
      setOwnSort(next);
    }
  };

  const selection = () => {
    if (active() < 0) {
      return [...order()];
    }
    const from = Math.min(anchor(), active());
    return [...order().subarray(from, Math.max(anchor(), active()) + 1)];
  };

  const copy = (all: boolean) => {
    const csv = toCsv(rows(), columns(), all ? order() : selection());
    navigator.clipboard.writeText(csv).then(
      () => toast({ message: "Copied as CSV", tone: "ok" }),
      () => toast({ message: "Could not copy", tone: "err" }),
    );
  };

  const exportCsv = () => {
    const url = URL.createObjectURL(
      new Blob([toCsv(rows(), columns(), order())], { type: "text/csv" }),
    );
    const link = document.createElement("a");
    link.href = url;
    link.download = `${props.exportName ?? "table"}.csv`;
    link.click();
    // Firefox and Safari read the blob after click returns, so release it a little later.
    setTimeout(() => URL.revokeObjectURL(url), 10_000);
  };

  const moveTo = (position: number, extend: boolean) => {
    const next = Math.max(0, Math.min(count() - 1, position));
    setActive(next);
    if (!extend || anchor() < 0) {
      setAnchor(next);
    }
    const element = scroller;
    if (element) {
      // Keep the active row clear of the sticky header.
      const header = rowHeight();
      const top = next * rowHeight();
      if (top < element.scrollTop) {
        element.scrollTop = top;
      } else if (top + rowHeight() > element.scrollTop + element.clientHeight - header) {
        element.scrollTop = top + rowHeight() - element.clientHeight + header;
      }
      setScrollTop(element.scrollTop);
    }
  };

  const onKey = (event: KeyboardEvent) => {
    // Header buttons handle their own keys: Enter and Space sort.
    if (count() === 0 || (event.target as Element).closest("[role='columnheader']")) {
      return;
    }
    const page = Math.max(1, Math.floor(viewport() / rowHeight()) - 1);
    const at = active();
    const mod = event.ctrlKey || event.metaKey;
    let handled = true;
    if (event.key === "ArrowDown") {
      moveTo(at + 1, event.shiftKey);
    } else if (event.key === "ArrowUp") {
      moveTo(at - 1, event.shiftKey);
    } else if (event.key === "PageDown") {
      moveTo(at + page, event.shiftKey);
    } else if (event.key === "PageUp") {
      moveTo(at - page, event.shiftKey);
    } else if (event.key === "Home") {
      moveTo(0, event.shiftKey);
    } else if (event.key === "End") {
      moveTo(count() - 1, event.shiftKey);
    } else if (mod && event.key.toLowerCase() === "a") {
      setAnchor(0);
      moveTo(count() - 1, true);
    } else if (mod && event.key.toLowerCase() === "c") {
      copy(false);
    } else if (event.key === "Enter" && at >= 0) {
      const row = rows()[order()[at] ?? -1];
      if (row !== undefined) {
        props.onActivate?.(row);
      }
    } else {
      handled = false;
    }
    if (handled) {
      event.preventDefault();
    }
  };

  const sortOf = (column: string) => keys().find((key) => key.column === column);
  const sortRank = (column: string) => keys().findIndex((key) => key.column === column) + 1;

  return (
    <div class={styles.wrap}>
      <div class={styles.toolbar}>
        <span class={styles.count}>
          {count() === 1 ? "1 row" : `${count().toLocaleString()} rows`}
        </span>
        <Button variant="ghost" onClick={() => copy(true)}>
          Copy CSV
        </Button>
        <Button variant="ghost" onClick={exportCsv}>
          Export CSV
        </Button>
      </div>
      <div
        ref={(element) => {
          scroller = element;
        }}
        role="grid"
        tabindex="0"
        aria-label={props.label}
        aria-rowcount={count() + 1}
        aria-colcount={columns().length}
        aria-multiselectable="true"
        aria-activedescendant={active() >= 0 ? `${id}-r${active()}-c0` : undefined}
        class={styles.grid}
        style={{ "--table-cols": template() }}
        onScroll={(event) => setScrollTop(event.currentTarget.scrollTop)}
        onKeyDown={onKey}
        onFocus={() => {
          if (active() < 0 && count() > 0) {
            moveTo(0, false);
          }
        }}
      >
        <div role="row" aria-rowindex={1} class={styles.header}>
          <For each={columns()}>
            {(column, index) => (
              <div
                role="columnheader"
                aria-label={column.label}
                aria-colindex={index() + 1}
                aria-sort={
                  sortRank(column.id) === 1
                    ? sortOf(column.id)?.dir === "asc"
                      ? "ascending"
                      : "descending"
                    : undefined
                }
                class={styles.headerCell}
                data-align={column.align ?? "start"}
              >
                <button
                  type="button"
                  class={styles.sort}
                  onClick={(event) => sortBy(column.id, event.shiftKey)}
                >
                  <span class={styles.headerLabel}>{column.label}</span>
                  <Show when={sortOf(column.id)}>
                    {(key) => (
                      <span class={styles.arrow} aria-hidden="true">
                        {key().dir === "asc" ? "▲" : "▼"}
                        <Show when={keys().length > 1}>{sortRank(column.id)}</Show>
                      </span>
                    )}
                  </Show>
                </button>
              </div>
            )}
          </For>
        </div>
        <div class={styles.body} style={{ height: `${count() * rowHeight()}px` }}>
          <Repeat count={shown()} from={first()}>
            {(position) => {
              const row = () => rows()[order()[position] ?? -1];
              return (
                <Show when={row() !== undefined}>
                  {/* The grid owns the keyboard: arrows move the active row, Enter opens it. */}
                  {/* oxlint-disable-next-line jsx-a11y/click-events-have-key-events */}
                  <div
                    role="row"
                    aria-rowindex={position + 2}
                    aria-selected={selected(position) ? "true" : "false"}
                    class={styles.row}
                    data-active={position === active() ? "" : undefined}
                    style={{ transform: `translateY(${position * rowHeight()}px)` }}
                    onClick={(event) => moveTo(position, event.shiftKey)}
                    onDblClick={() => {
                      const value = row();
                      if (value !== undefined) {
                        props.onActivate?.(value);
                      }
                    }}
                  >
                    <For each={columns()}>
                      {(column, index) => (
                        <div
                          role="gridcell"
                          id={`${id}-r${position}-c${index()}`}
                          aria-colindex={index() + 1}
                          class={styles.cell}
                          data-align={column.align ?? "start"}
                        >
                          {/* Columns are fixed, so this picks once per cell, not per update. */}
                          {/* The grid keeps Tab, so links skip it; Enter opens the row. */}
                          {column.href ? (
                            <a href={column.href(row() as Row)} tabindex="-1">
                              {textOf(column, row() as Row)}
                            </a>
                          ) : (
                            textOf(column, row() as Row)
                          )}
                        </div>
                      )}
                    </For>
                  </div>
                </Show>
              );
            }}
          </Repeat>
        </div>
      </div>
    </div>
  );
}
