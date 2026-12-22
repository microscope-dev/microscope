import { createSignal } from "solid-js";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import type { Source } from "../src/dashboards/Board";
import { newPanel, Session } from "../src/dashboards/editor";
import { EditorTime } from "../src/dashboards/editor/time";
import type { Dashboard, Panel } from "../src/dashboards/model";
import { act, expectAccessible, render } from "./render";

const saved: Panel = { id: "a", title: "Rate", width: 6, sql: "SELECT t FROM logs", view: "bars" };
const board: Dashboard = { version: 1, title: "Board", panels: [saved] };
const cloud: Source = { name: "", scope: { org: 1 }, inputs: [], kind: "cloud" };

interface Read {
  sql: string;
  explain: boolean;
  signal: AbortSignal | null | undefined;
  /** Columns are written `name:type`. */
  answer: (columns: string, rows?: unknown[][]) => void;
  text: (body: string, status?: number) => void;
}
let reads: Read[] = [];

beforeEach(async () => {
  await page.viewport(1280, 800);
  reads = [];
  const fetch = window.fetch;
  vi.spyOn(window, "fetch").mockImplementation((url, init) => {
    if (url !== "/api/query/sql") return fetch(url, init);
    const body = JSON.parse(String(init?.body)) as { sql: string; explain?: boolean };
    return new Promise((resolve) => {
      const text = (reply: string, status = 200) => resolve(new Response(reply, { status }));
      reads.push({
        sql: body.sql,
        explain: body.explain === true,
        signal: init?.signal,
        text,
        answer: (columns, rows = []) => {
          const meta = columns.split(" ").map((each) => {
            const [name, type] = each.split(":");
            return { name, type };
          });
          const lines = [
            { type: "meta", schema_version: 1, columns: meta },
            ...rows.map((values) => ({ type: "row", values })),
          ];
          text(lines.map((line) => JSON.stringify(line)).join("\n"));
        },
      });
    });
  });
});
afterEach(() => {
  vi.restoreAllMocks();
});

const read = async (index: number) => {
  await expect.poll(() => reads.length).toBe(index + 1);
  const found = reads[index];
  if (!found) throw new Error("no read");
  return found;
};
const button = (name: string) => page.getByRole("button", { name, exact: true });
const tab = (name: string) => page.getByRole("tab", { name, exact: true });
const radio = (name: string) => page.getByRole("radio", { name, exact: true });
const pick = (name: string) => page.getByText(name, { exact: true });
const column = (name: string) => page.getByRole("combobox", { name, exact: true });
const chart = () => page.getByRole("region", { name: "Chart" });
const preview = () => chart().element().firstElementChild as HTMLElement | null;
const dimmed = () => preview()?.dataset.stale !== undefined;
const sql = () => page.getByLabelText("SQL", { exact: true });
const mod = /Mac/u.test(navigator.userAgent) ? "Meta" : "Control";
const minute = 60_000_000_000;
const points = [
  [minute, 3],
  [2 * minute, 5],
];

function setup(panel?: Panel) {
  const [source, bind] = createSignal(cloud);
  const change = vi.fn<(board: Dashboard) => void>();
  const close = vi.fn();
  const dashboard = panel ? { ...board, panels: [panel] } : board;
  render(() => (
    <EditorTime value={() => <button type="button">Last hour</button>}>
      <Session
        dashboard={dashboard}
        source={source()}
        change={change}
        close={close}
        initialPanel={panel ?? newPanel(board, cloud)}
      />
    </EditorTime>
  ));
  return { change, close, bind: (next: Source) => act(() => bind(next)) };
}

test("editing the query dims the last chart until it runs again", async () => {
  setup(saved);
  (await read(0)).answer("t:timestamp value:int", points);
  await expect.element(page.getByRole("status")).toMatchTextContent(/^2 rows in \d+ ms$/u);
  await expect.element(chart().getByRole("listbox")).toBeVisible();
  expect(preview()).not.toHaveAttribute("data-stale");

  await sql().click();
  await userEvent.keyboard(" WHERE x");
  await expect.poll(dimmed).toBe(true);
  await expect.element(chart().getByRole("listbox")).toBeVisible();
  await expect.element(page.getByRole("cell", { name: "5", exact: true })).toBeVisible();
  expect(reads).toHaveLength(1);

  await userEvent.keyboard(`{${mod}>}{Enter}{/${mod}}`);
  const next = await read(1);
  expect(next.sql).toContain("WHERE x");
  next.answer("t:timestamp value:int", [...points, [3 * minute, 7]]);
  await expect.element(page.getByRole("status")).toMatchTextContent(/^3 rows/u);
  expect(preview()).not.toHaveAttribute("data-stale");
});

test("Format changes the layout, not the answer", async () => {
  setup({ ...saved, sql: "SELECT t,value FROM logs WHERE service = 'checkout' ORDER BY t" });
  (await read(0)).answer("t:timestamp value:int", points);
  await expect.element(chart().getByRole("listbox")).toBeVisible();
  await sql().click();
  await userEvent.keyboard(`{${mod}>}a{/${mod}}SELECT t,value FROM logs ORDER BY t`);
  await button("Run").click();
  (await read(1)).answer("t:timestamp value:int", points);
  await expect.poll(dimmed).toBe(false);
  await button("Format").click();
  await expect
    .poll(() => (sql().element() as HTMLElement).innerText)
    .toBe("SELECT t, value\nFROM logs\nORDER BY t");
  expect(preview()).not.toHaveAttribute("data-stale");
  expect(reads).toHaveLength(2);
});

test("a failed query keeps the last chart, dimmed, and says what went wrong", async () => {
  setup(saved);
  (await read(0)).answer("t:timestamp value:int", points);
  await expect.element(chart().getByRole("listbox")).toBeVisible();
  await sql().click();
  await userEvent.keyboard("z");
  await button("Run").click();
  (await read(1)).text('{"error":"unknown table logsz"}', 400);
  await expect.element(page.getByRole("alert")).toMatchTextContent(/unknown table logsz/u);
  expect(preview()).toHaveAttribute("data-stale");
  await expect.element(page.getByRole("status")).toHaveTextContent("");
  await userEvent.keyboard(" ");
  await sql().click();
  await userEvent.keyboard("{Backspace}");
  await expect.element(page.getByRole("alert")).not.toBeInTheDocument();
});

test("a new time runs the query again and drops the older answer", async () => {
  const { bind } = setup(saved);
  const slow = await read(0);
  bind({ ...cloud, scope: { org: 1, seconds: 60 } });
  expect(slow.signal?.aborted).toBe(true);
  (await read(1)).answer("t:timestamp value:int", points);
  await expect.element(page.getByRole("status")).toMatchTextContent(/^2 rows/u);
  await expect.element(button("Last hour")).toBeVisible();
});

test("the preview says when nothing matched, and for whom", async () => {
  const { bind } = setup(saved);
  bind({ ...cloud, scope: { org: 1, service: "checkout", environment: "dev" } });
  (await read(1)).answer("t:timestamp value:int");
  await expect.element(pick("No rows for checkout · dev in this time range")).toBeVisible();
});

test("charts that cannot draw the query are marked and say why", async () => {
  setup({ ...saved, view: "table" });
  (await read(0)).answer("t:timestamp value:int", points);
  const tile = (name: string) => radio(name).element().closest("label");
  await expect.poll(() => tile("Logs")?.dataset.misfit).toBe("");
  expect(tile("Logs")?.title).toBe("Severity needs the log level column, severity");
  for (const name of ["Table", "Line", "Bars"])
    expect(tile(name)).not.toHaveAttribute("data-misfit");
  expect(tile("Stat")?.title).toBe("Aggregate to one row");
  await pick("Logs").click();
  await expect.element(chart()).toMatchTextContent(/Severity needs the log level column/u);
  await expect.element(column("Severity")).toHaveAttribute("aria-invalid", "true");
  await expectAccessible();

  await button("Use an example query").click();
  const example = await read(1);
  expect(example.sql).toMatch(/^SELECT ts, severity, body/u);
  example.answer("ts:timestamp severity:severity body:string", [[minute, "info", "hello"]]);
  await expect.element(chart().getByRole("listbox")).toBeVisible();
  await expect.element(radio("Logs")).toBeChecked();
  expect(preview()).not.toHaveAttribute("data-stale");
});

test("columns show what was found, and map only what someone changes", async () => {
  const { change } = setup({ ...saved, view: "line" });
  (await read(0)).answer("t:timestamp hits:int misses:int", [[minute, 3, 4]]);
  await expect.element(column("Time")).toHaveValue("t");
  await expect.element(column("Value")).toHaveValue("");
  await expect.element(chart()).toMatchTextContent(/Choose the value column/u);
  await column("Value").selectOptions("misses");
  await expect.element(column("Value")).toHaveValue("misses");
  await expect.element(chart().getByRole("listbox")).toBeVisible();
  await button("Apply").click();
  await expect.poll(() => change.mock.calls.length).toBe(1);
  expect(change.mock.calls[0]?.[0].panels).toEqual([
    { ...saved, view: { mark: "line", fields: { value: "misses" } } },
  ]);
});

test("a mapped column the query stopped returning stays selected and can be cleared", async () => {
  setup({ ...saved, view: { mark: "line", fields: { value: "gone" } } });
  (await read(0)).answer("t:timestamp value:int", points);
  await expect.element(column("Value")).toHaveValue("gone");
  await expect
    .element(chart())
    .toMatchTextContent(/Value uses gone, which this query does not return/u);
  await column("Value").selectOptions("Automatic");
  await expect.element(column("Value")).toHaveValue("value");
  await expect.element(chart().getByRole("listbox")).toBeVisible();
});

test("a new panel follows its query until someone picks a chart", async () => {
  setup();
  await expect.element(radio("Logs")).toBeChecked();
  (await read(0)).answer("t:timestamp value:int", points);
  await expect.element(radio("Line")).toBeChecked();
  await pick("Bars").click();
  await button("Run").click();
  (await read(1)).answer("name:string total:int", [["a", 1]]);
  await expect.element(chart()).toMatchTextContent(/Time needs a timestamp/u);
  await expect.element(radio("Bars")).toBeChecked();
});

test("a saved panel keeps its chart when the query stops fitting it", async () => {
  setup(saved);
  (await read(0)).answer("name:string total:int", [["a", 1]]);
  await expect.element(chart()).toMatchTextContent(/Time needs a timestamp/u);
  await expect.element(radio("Bars")).toBeChecked();
});

test("an example replaces the query, runs, and draws", async () => {
  setup(saved);
  (await read(0)).answer("t:timestamp value:int", points);
  await tab("Examples").click();
  await page.getByRole("button", { name: /^p50 and p99 per route/u }).click();
  const example = await read(1);
  expect(example.sql).toMatch(/^SELECT name, count/u);
  example.answer("name:string requests:int p50:duration p99:duration", [["/", 1, 2, 3]]);
  await expect.element(radio("Table")).toBeChecked();
  await expect.poll(dimmed).toBe(false);
  await expect.element(tab("Examples")).toHaveAttribute("aria-selected", "true");
});

test("Tables opens on the query's table, finds columns, and inserts them", async () => {
  setup({ ...saved, sql: "SELECT  FROM spans" });
  (await read(0)).answer("t:timestamp value:int", points);
  await tab("Tables").click();
  await expect.element(button("spans")).toHaveAttribute("aria-current", "true");
  const names = () =>
    Array.from(
      document.querySelectorAll("[role=tabpanel] button code:first-child"),
      (each) => each.textContent,
    );
  // A table's own columns come before the ones every table has.
  await expect.poll(() => names().slice(0, 3)).toEqual(["ts", "duration", "name"]);
  expect(names().indexOf("host")).toBeGreaterThan(names().indexOf("resource"));
  await expectAccessible();

  await page.getByRole("searchbox", { name: "Find a column" }).fill("severity");
  expect(names()).toEqual([]);
  await page.getByRole("button", { name: /^logs/u }).click();
  await expect.poll(names).toEqual(["severity"]);
  await sql().click();
  await userEvent.keyboard("{Home}{ArrowRight>7/}");
  await page.getByRole("button", { name: /^severity/u }).click();
  await expect.element(sql()).toHaveTextContent("SELECT severity FROM spans");
  await expect.element(sql()).toHaveFocus();
});

test("Explain opens a plan that goes away with the query it was for", async () => {
  setup(saved);
  (await read(0)).answer("t:timestamp value:int", points);
  await expect.element(page.getByRole("status")).toMatchTextContent(/^2 rows/u);
  await button("More").click();
  await page.getByRole("menuitem", { name: "Explain" }).click();
  const plan = await read(1);
  expect(plan.explain).toBe(true);
  plan.text("Scan logs");
  await expect.element(tab("Plan")).toHaveAttribute("aria-selected", "true");
  await expect.element(page.getByText("Scan logs")).toBeVisible();
  await sql().click();
  await userEvent.keyboard("x");
  await expect.element(tab("Plan")).not.toBeInTheDocument();
  await expect.element(tab("Results")).toHaveAttribute("aria-selected", "true");
});

test("the chart stays in view while its settings scroll", async () => {
  await page.viewport(1100, 520);
  setup({ ...saved, view: "waterfall" });
  (await read(0)).answer("ts:timestamp duration:duration name:string", [[minute, 5, "a"]]);
  await expect.element(column("Status")).toBeInTheDocument();
  const before = preview()?.getBoundingClientRect().top;
  const settings = preview()?.nextElementSibling;
  settings?.scrollTo(0, 9999);
  await expect.poll(() => settings?.scrollTop).toBeGreaterThan(0);
  expect(preview()?.getBoundingClientRect().top).toBe(before);
});

test("on a phone the query and chart settings take turns below the chart", async () => {
  await page.viewport(390, 844);
  setup(saved);
  (await read(0)).answer("t:timestamp value:int", points);
  await expect.element(chart().getByRole("listbox")).toBeVisible();
  await expect.element(sql()).toBeVisible();
  await expect.element(column("Time")).not.toBeInTheDocument();
  await button("Chart").click();
  await expect.element(column("Time")).toBeVisible();
  await expect.element(sql()).not.toBeVisible();
  await expect.element(chart().getByRole("listbox")).toBeVisible();
  expect(document.querySelector("dialog")?.scrollWidth).toBe(390);
});

test("switching data and back restores the saved chart", async () => {
  setup(saved);
  (await read(0)).answer("t:timestamp value:int", points);
  await button("CPU profile").click();
  await expect.element(radio("Flame")).toBeChecked();
  await expect.element(sql()).not.toBeInTheDocument();
  await button("SQL").click();
  await expect.element(radio("Bars")).toBeChecked();
  await read(1);
});
