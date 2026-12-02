/** Sorting and CSV for the virtualized table, kept free of the DOM so they test fast. */

export type Cell = string | number | null;

export interface Column<Row> {
  id: string;
  label: string;
  value: (row: Row) => Cell;
  /** How the cell shows; defaults to the value as text. */
  format?: (value: Cell, row: Row) => string;
  align?: "start" | "end";
  /** A CSS grid track, such as 1fr or 120px. */
  width?: string;
  /** Makes the cell a link, such as a row's name to its own page. */
  href?: (row: Row) => string;
}

export interface SortKey {
  column: string;
  dir: "asc" | "desc";
}

const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });

/** Orders two non-empty cells: numbers numerically, text naturally, NaN last. */
function compareCells(a: string | number, b: string | number): number {
  if (typeof a === "number" && typeof b === "number") {
    if (Number.isNaN(a) || Number.isNaN(b)) {
      return Number(Number.isNaN(a)) - Number(Number.isNaN(b));
    }
    return a - b;
  }
  return collator.compare(String(a), String(b));
}

/**
 * Row indexes in sorted order, by each key in turn. Ties keep the input order, so sorting is
 * stable and a second key only breaks ties in the first.
 */
export function sortRows<Row>(
  rows: readonly Row[],
  columns: readonly Column<Row>[],
  keys: readonly SortKey[],
): Uint32Array {
  const order = new Uint32Array(rows.length);
  for (let at = 0; at < rows.length; at += 1) {
    order[at] = at;
  }
  const active = keys.flatMap((key) => {
    const column = columns.find((each) => each.id === key.column);
    if (!column) {
      return [];
    }
    // Read each value once; a comparator that calls value() would do it n log n times.
    const values = rows.map((row) => column.value(row));
    return [{ values, sign: key.dir === "asc" ? 1 : -1 }];
  });
  if (active.length === 0) {
    return order;
  }
  return order.toSorted((a, b) => {
    for (const { values, sign } of active) {
      const left = values[a] ?? null;
      const right = values[b] ?? null;
      // Empty cells stay last in both directions.
      if (left === null || right === null) {
        if (left !== right) {
          return left === null ? 1 : -1;
        }
        continue;
      }
      const result = compareCells(left, right);
      if (result !== 0) {
        return result * sign;
      }
    }
    return a - b;
  });
}

/**
 * Clicking a header sorts by it alone, or flips it when it is already the only key. With Shift,
 * it is added as the next key, flipped, or removed after descending.
 */
export function nextSort(keys: readonly SortKey[], column: string, add: boolean): SortKey[] {
  const at = keys.findIndex((key) => key.column === column);
  const current = keys[at];
  if (!add) {
    return current && keys.length === 1
      ? [{ column, dir: current.dir === "asc" ? "desc" : "asc" }]
      : [{ column, dir: "asc" }];
  }
  if (!current) {
    return [...keys, { column, dir: "asc" }];
  }
  if (current.dir === "asc") {
    return keys.map((key) => (key.column === column ? { column, dir: "desc" } : key));
  }
  return keys.filter((key) => key.column !== column);
}

/** One CSV field, quoted when it holds a comma, quote, or line break (RFC 4180). */
export function csvField(text: string): string {
  // A leading =, +, -, or @ makes spreadsheets run the cell as a formula; a quote mark stops it.
  const safe = /^[=+\-@\t\r]/u.test(text) && Number.isNaN(Number(text)) ? `'${text}` : text;
  return /[",\r\n]/u.test(safe) ? `"${safe.replaceAll('"', '""')}"` : safe;
}

export function toCsv<Row>(
  rows: readonly Row[],
  columns: readonly Column<Row>[],
  order: Iterable<number>,
): string {
  const lines = [columns.map((column) => csvField(column.label)).join(",")];
  for (const at of order) {
    const row = rows[at];
    if (row === undefined) {
      continue;
    }
    lines.push(
      columns
        .map((column) => {
          const value = column.value(row);
          return csvField(value === null ? "" : String(value));
        })
        .join(","),
    );
  }
  return `${lines.join("\r\n")}\r\n`;
}
