import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { type Column, csvField, nextSort, sortRows, toCsv } from "../src/table/rows";

interface Row {
  name: string | null;
  n: number | null;
}

const COLUMNS: Column<Row>[] = [
  { id: "name", label: "Name", value: (row) => row.name },
  { id: "n", label: "N", value: (row) => row.n },
];

const anyRows = fc.array(
  fc.record({
    name: fc.option(fc.constantFrom("a", "B", "a10", "a9", "c"), { nil: null }),
    n: fc.option(fc.integer({ min: -3, max: 3 }), { nil: null }),
  }),
  { maxLength: 80 },
);

/** Parses RFC 4180 CSV, independently of toCsv, to check what a spreadsheet would read. */
function parseCsv(text: string): string[][] {
  const rows: string[][] = [];
  let row: string[] = [];
  let field = "";
  let quoted = false;
  for (let at = 0; at < text.length; at += 1) {
    const char = text[at];
    if (quoted) {
      if (char === '"' && text[at + 1] === '"') {
        field += '"';
        at += 1;
      } else if (char === '"') {
        quoted = false;
      } else {
        field += char;
      }
    } else if (char === '"') {
      quoted = true;
    } else if (char === ",") {
      row.push(field);
      field = "";
    } else if (char === "\r" && text[at + 1] === "\n") {
      row.push(field);
      rows.push(row);
      row = [];
      field = "";
      at += 1;
    } else {
      field += char;
    }
  }
  return rows;
}

describe("table rows", () => {
  test("multi-column sort orders by each key in turn, keeps ties stable, and puts empty cells last", () => {
    fc.assert(
      fc.property(
        anyRows,
        fc.constantFrom("asc" as const, "desc" as const),
        fc.constantFrom("asc" as const, "desc" as const),
        (rows, first, second) => {
          const order = [
            ...sortRows(rows, COLUMNS, [
              { column: "n", dir: first },
              { column: "name", dir: second },
            ]),
          ];
          expect(order.toSorted((a, b) => a - b)).toEqual(rows.map((_, at) => at));
          for (let at = 1; at < order.length; at += 1) {
            const a = rows[order[at - 1] ?? 0] as Row;
            const b = rows[order[at] ?? 0] as Row;
            if (a.n !== b.n) {
              // Empty last, otherwise in the key's direction.
              expect(
                a.n === null
                  ? false
                  : b.n === null
                    ? true
                    : first === "asc"
                      ? a.n < b.n
                      : a.n > b.n,
              ).toBe(true);
              continue;
            }
            if (a.name !== b.name && a.name?.toLowerCase() !== b.name?.toLowerCase()) {
              if (a.name === null || b.name === null) {
                expect(a.name).not.toBeNull();
                continue;
              }
              const cmp = a.name.localeCompare(b.name, undefined, {
                numeric: true,
                sensitivity: "base",
              });
              expect(second === "asc" ? cmp < 0 : cmp > 0).toBe(true);
              continue;
            }
            // Equal on every key: input order.
            expect((order[at - 1] ?? 0) < (order[at] ?? 0)).toBe(true);
          }
        },
      ),
    );
  });

  test("numbers sort numerically and text naturally", () => {
    const rows: Row[] = [
      { name: "a10", n: 10 },
      { name: "a9", n: 9 },
      { name: "B", n: -1 },
    ];
    expect([...sortRows(rows, COLUMNS, [{ column: "n", dir: "asc" }])]).toEqual([2, 1, 0]);
    expect([...sortRows(rows, COLUMNS, [{ column: "name", dir: "asc" }])]).toEqual([1, 0, 2]);
  });

  test("header clicks: plain sorts by one column or flips it, Shift adds, flips, then removes", () => {
    expect(nextSort([], "a", false)).toEqual([{ column: "a", dir: "asc" }]);
    expect(nextSort([{ column: "a", dir: "asc" }], "a", false)).toEqual([
      { column: "a", dir: "desc" },
    ]);
    const two = nextSort([{ column: "a", dir: "asc" }], "b", true);
    expect(two).toEqual([
      { column: "a", dir: "asc" },
      { column: "b", dir: "asc" },
    ]);
    // A plain click on a key in a multi-sort replaces the whole sort.
    expect(nextSort(two, "a", false)).toEqual([{ column: "a", dir: "asc" }]);
    const flipped = nextSort(two, "b", true);
    expect(flipped[1]).toEqual({ column: "b", dir: "desc" });
    expect(nextSort(flipped, "b", true)).toEqual([{ column: "a", dir: "asc" }]);
  });

  test("CSV round-trips any text through a standard parser and defuses formulas", () => {
    fc.assert(
      fc.property(
        fc.array(fc.array(fc.string({ maxLength: 8 }), { minLength: 2, maxLength: 2 }), {
          maxLength: 10,
        }),
        (cells) => {
          const rows = cells.map(([name, other]) => ({ name: name ?? "", n: other ?? "" }));
          const columns: Column<{ name: string; n: string }>[] = [
            { id: "name", label: "Name", value: (row) => row.name },
            { id: "n", label: 'N, "quoted"', value: (row) => row.n },
          ];
          const parsed = parseCsv(toCsv(rows, columns, rows.keys()));
          expect(parsed[0]).toEqual(["Name", 'N, "quoted"']);
          const defuse = (text: string) =>
            /^[=+\-@\t\r]/u.test(text) && Number.isNaN(Number(text)) ? `'${text}` : text;
          expect(parsed.slice(1)).toEqual(rows.map((row) => [defuse(row.name), defuse(row.n)]));
        },
      ),
    );
    expect(csvField('=HYPERLINK("x")')).toBe('"\'=HYPERLINK(""x"")"');
    expect(csvField("-5")).toBe("-5");
  });
});
