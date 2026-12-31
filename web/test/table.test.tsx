import { createSignal, flush } from "solid-js";
import { describe, expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import { setPrefs } from "../src/prefs";
import type { Column, SortKey } from "../src/table/rows";
import { Table } from "../src/table/Table";
import { expectBudget, measure, PERF } from "./perf";
import { expectAccessible, render, settleTransitions } from "./render";

interface Fn {
  name: string;
  self: number;
  total: number;
  module: string;
}

function functions(count: number): Fn[] {
  return Array.from({ length: count }, (_, at) => ({
    name: `fn_${String(at).padStart(6, "0")}`,
    self: (at * 7919) % 1000,
    total: 1000 + ((at * 104_729) % 5000),
    module: ["core", "net", "db", "json"][at % 4] ?? "core",
  }));
}

const COLUMNS: Column<Fn>[] = [
  { id: "name", label: "Function", value: (row) => row.name, width: "minmax(160px, 2fr)" },
  { id: "module", label: "Module", value: (row) => row.module, width: "90px" },
  { id: "self", label: "Self", value: (row) => row.self, align: "end", width: "80px" },
  { id: "total", label: "Total", value: (row) => row.total, align: "end", width: "80px" },
];

function mountTable(rows: Fn[], width = 700, height = 400) {
  const [sort, setSort] = createSignal<SortKey[]>([]);
  const opened: Fn[] = [];
  render(() => (
    <div style={{ width: `${width}px`, height: `${height}px` }}>
      <Table
        label="Top functions"
        rows={rows}
        columns={COLUMNS}
        sort={sort()}
        onSort={setSort}
        onActivate={(row) => opened.push(row)}
      />
    </div>
  ));
  return { sort, opened };
}

const grid = () => page.getByRole("grid", { name: "Top functions" });
const domRows = () => document.querySelectorAll("[role='grid'] [role='row'][aria-selected]");
const firstName = () => domRows()[0]?.querySelector("[role='gridcell']")?.textContent;

describe("virtualized table", () => {
  test("100k rows keep only the visible rows in the DOM and expose grid semantics", async () => {
    await page.viewport(1000, 700);
    mountTable(functions(100_000));
    flush();
    expect(domRows().length).toBeGreaterThan(10);
    expect(domRows().length).toBeLessThan(60);
    expect(grid().element().getAttribute("aria-rowcount")).toBe("100001");
    await expectAccessible();
  });

  test("scrolling 100k rows stays well inside a 60fps frame", PERF, async () => {
    await page.viewport(1000, 700);
    mountTable(functions(100_000));
    flush();
    const element = grid().element() as HTMLElement;
    const costs = await measure(30, (step) => {
      element.scrollTop = (step + 1) * 37_123;
      element.dispatchEvent(new Event("scroll"));
      flush();
      void element.getBoundingClientRect();
      void domRows()[0]?.getBoundingClientRect();
    });
    expectBudget("100k-row table scroll frame", costs, "p95", 8);
    const top = Number(domRows()[0]?.getAttribute("aria-rowindex")) - 2;
    const rowH = Number(getComputedStyle(element).getPropertyValue("--row-h").replace("px", ""));
    expect(Math.abs(top - Math.floor(element.scrollTop / rowH))).toBeLessThanOrEqual(8);
  });

  test("header click sorts, Shift+click adds a key, and aria-sort follows", async () => {
    await page.viewport(1000, 700);
    const { sort } = mountTable(functions(1000));
    await userEvent.click(page.getByRole("button", { name: "Self" }));
    flush();
    expect(sort()).toEqual([{ column: "self", dir: "asc" }]);
    expect(
      page.getByRole("columnheader", { name: "Self" }).element().getAttribute("aria-sort"),
    ).toBe("ascending");
    await userEvent.click(page.getByRole("button", { name: "Self" }));
    flush();
    expect(sort()).toEqual([{ column: "self", dir: "desc" }]);
    const selfCell = domRows()[0]?.querySelectorAll("[role='gridcell']")[2]?.textContent;
    expect(Number(selfCell)).toBe(999);
    await userEvent.keyboard("{Shift>}");
    await userEvent.click(page.getByRole("button", { name: "Module" }));
    await userEvent.keyboard("{/Shift}");
    flush();
    expect(sort()).toEqual([
      { column: "self", dir: "desc" },
      { column: "module", dir: "asc" },
    ]);
  });

  test("keyboard moves the active row, selects a range, copies CSV, and opens with Enter", async () => {
    await page.viewport(1000, 700);
    const { opened } = mountTable(functions(1000));
    let copied = "";
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText: (text: string) => ((copied = text), Promise.resolve()) },
    });
    (grid().element() as HTMLElement).focus();
    flush();
    await userEvent.keyboard("{ArrowDown}{ArrowDown}{Shift>}{ArrowDown}{ArrowDown}{/Shift}");
    flush();
    expect(document.querySelectorAll("[role='row'][aria-selected='true']")).toHaveLength(3);
    const active = grid().element().getAttribute("aria-activedescendant") ?? "";
    expect(document.querySelector(`#${CSS.escape(active)}`)?.textContent).toBe("fn_000004");
    await userEvent.keyboard("{Control>}c{/Control}");
    flush();
    await expect
      .poll(() => copied)
      .toBe(
        "Function,Module,Self,Total\r\nfn_000002,db,838,5458\r\nfn_000003,json,757,5187\r\nfn_000004,core,676,4916\r\n",
      );
    await userEvent.keyboard("{End}");
    flush();
    expect([...domRows()].at(-1)?.textContent).toContain("fn_000999");
    await userEvent.keyboard("{Enter}");
    expect(opened.map((row) => row.name)).toEqual(["fn_000999"]);
    expect(firstName()).not.toBe("fn_000000");
  });

  test("sort headers work from the keyboard, and Enter on a header sorts instead of opening a row", async () => {
    await page.viewport(1000, 700);
    const { sort, opened } = mountTable(functions(50));
    (grid().element() as HTMLElement).focus();
    flush();
    await userEvent.keyboard("{ArrowDown}");
    (page.getByRole("button", { name: "Total" }).element() as HTMLElement).focus();
    await userEvent.keyboard("{Enter}");
    flush();
    expect(sort()).toEqual([{ column: "total", dir: "asc" }]);
    expect(opened).toEqual([]);
    (page.getByRole("button", { name: "Function" }).element() as HTMLElement).focus();
    await userEvent.keyboard("{Tab}");
    expect(document.activeElement?.textContent).toContain("Module");
  });

  test("row positions follow a density switch, and the cursor survives the list shrinking", async () => {
    await page.viewport(1440, 900);
    const [rows, setRows] = createSignal(functions(500));
    render(() => (
      <div style={{ width: "700px", height: "400px" }}>
        <Table label="Top functions" rows={rows()} columns={COLUMNS} />
      </div>
    ));
    flush();
    const gap = () => {
      const [first, second] = [...domRows()];
      return (second?.getBoundingClientRect().top ?? 0) - (first?.getBoundingClientRect().top ?? 0);
    };
    expect(gap()).toBe(24);
    setPrefs({ density: "comfortable" });
    await expect.poll(() => (flush(), gap())).toBe(30);
    expect(domRows()[0]?.getBoundingClientRect().height).toBe(30);

    (grid().element() as HTMLElement).focus();
    await userEvent.keyboard("{End}");
    flush();
    setRows(functions(10));
    flush();
    const active = grid().element().getAttribute("aria-activedescendant") ?? "";
    expect(document.querySelector(`#${CSS.escape(active)}`)?.textContent).toBe("fn_000009");
    setRows([]);
    flush();
    expect(grid().element().getAttribute("aria-activedescendant")).toBeNull();
  });

  test("rows built inline are built once per update, not once per visible row", async () => {
    await page.viewport(1440, 900);
    const [size, setSize] = createSignal(2000);
    let builds = 0;
    const build = () => {
      builds += 1;
      return functions(size());
    };
    render(() => (
      <div style={{ width: "700px", height: "400px" }}>
        <Table label="Top functions" rows={build()} columns={COLUMNS} />
      </div>
    ));
    flush();
    expect(domRows().length).toBeGreaterThan(10);
    expect(builds).toBe(1);

    setSize(1500);
    flush();
    expect(builds).toBe(2);
    expect(grid().element().getAttribute("aria-rowcount")).toBe("1501");
  });

  for (const [name, width, height] of [
    ["tablet", 820, 1180],
    ["phone", 390, 844],
  ] as const) {
    test(`${name}: no sideways page scroll, 44px rows, and axe passes in both themes`, async () => {
      await page.viewport(width, height);
      render(() => (
        <div
          style={{ width: "100%", height: "600px", display: "flex", "flex-direction": "column" }}
        >
          <div style={{ flex: "1", "min-height": "0" }}>
            <Table label="Top functions" rows={functions(500)} columns={COLUMNS} />
          </div>
        </div>
      ));
      flush();
      expect(document.documentElement.scrollWidth).toBeLessThanOrEqual(width);
      expect(domRows()[0]?.getBoundingClientRect().height).toBe(44);
      for (const theme of ["light", "dark"] as const) {
        setPrefs({ mode: theme });
        settleTransitions();
        await expectAccessible();
      }
    });
  }
});
