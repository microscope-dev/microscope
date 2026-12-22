import { createSignal } from "solid-js";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import type { Source } from "../src/dashboards/Board";
import { Editor } from "../src/dashboards/editor";
import type { Dashboard } from "../src/dashboards/model";
import { refresh } from "../src/dashboards/packages";
import { act, render } from "./render";

const board: Dashboard = {
  version: 1,
  title: "Original",
  panels: [
    { id: "a", title: "Events", width: 7, view: "logs", sql: "SELECT * FROM logs" },
    { id: "b", title: "Other", width: 5, profile: "cpu", view: { mark: "unknown", setting: 42 } },
  ],
};
const cloud: Source = { name: "Hosted", scope: { org: 1 }, inputs: [], kind: "cloud" };
const button = (name: string) => page.getByRole("button", { name, exact: true });
const mod = /Mac/u.test(navigator.userAgent) ? "Meta" : "Control";
const selectAll = `{${mod}>}a{/${mod}}`;
const undo = `{${mod}>}z{/${mod}}`;
// The radio itself is visually hidden; people click its tile.
const chart = (name: string) => page.getByText(name, { exact: true });
beforeEach(() => page.viewport(1280, 800));
/** Answers every query with these columns, written `name:type`, and rows. */
function answer(columns: string, rows: unknown[][]) {
  const fetch = window.fetch;
  const meta = {
    type: "meta",
    schema_version: 1,
    columns: columns.split(" ").map((each) => {
      const [name, type] = each.split(":");
      return { name, type };
    }),
  };
  const lines = [meta, ...rows.map((values) => ({ type: "row", values }))];
  const text = lines.map((line) => JSON.stringify(line)).join("\n");
  return vi
    .spyOn(window, "fetch")
    .mockImplementation((url, init) =>
      url === "/api/query/sql" ? Promise.resolve(new Response(text)) : fetch(url, init),
    );
}
afterEach(() => {
  refresh([]);
  vi.restoreAllMocks();
});

test("custom controls save typed settings and role mappings without embedding code", async () => {
  const change = vi.fn();
  const mark = "team/trend@1";
  const manifest = {
    id: mark,
    projection: "line",
    options: { scale: 1, grid: true, legend: "CPU" },
  };
  answer("ts:timestamp seen:timestamp value:int", [[1, 2, 3]]);
  refresh([{ name: "trend", source: `// microscope: ${JSON.stringify(manifest)}` }]);
  render(() => <Editor dashboard={board} source={cloud} change={change} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  await chart(mark).click();
  await page.getByRole("combobox", { name: "Time" }).selectOptions("ts");
  await page.getByLabelText("scale").fill("0");
  await button("Apply").click();
  await expect.element(page.getByText("scale: expected a positive number")).toBeVisible();
  await page.getByLabelText("scale").fill("0.5");
  await page.getByLabelText("grid").click();
  await page.getByLabelText("legend").fill("Total");
  await button("Apply").click();
  await button("Save").click();
  const view = {
    mark,
    digest: expect.stringMatching(/^sha256:[a-f0-9]{64}$/u),
    fields: { time: "ts" },
    scale: 0.5,
    grid: false,
    legend: "Total",
  };
  expect(change).toHaveBeenCalledWith({
    ...board,
    panels: [{ ...board.panels[0], view }, board.panels[1]],
  });
});

test("JSON validates width and panel edits and undo preserve layout", async () => {
  const change = vi.fn();
  render(() => <Editor dashboard={board} source={cloud} change={change} />);
  await button("Edit").click();
  await button("Edit JSON").click();
  const sql = "SELECT ts FROM logs";
  const panel = { ...board.panels[0], sql, width: 8, view: { mark: "logs", panelHeight: 360 } };
  const json = page.getByLabelText("Dashboard JSON");
  await json.fill(JSON.stringify({ ...board, panels: [{ ...panel, width: 13 }, board.panels[1]] }));
  await button("Apply").click();
  await expect
    .poll(() => document.body.textContent)
    .toContain("/panels/0/width: expected an integer from 1 to 12");
  await json.fill(JSON.stringify({ ...board, panels: [panel, board.panels[1]] }));
  await button("Apply").click();
  await button("Edit panel").first().click();
  await expect.element(page.getByLabelText("SQL", { exact: true })).toHaveTextContent(sql);
  await expect.element(page.getByRole("radio", { name: "Logs" })).toBeChecked();
  await chart("Table").click();
  await button("Apply").click();
  await button("Remove").first().click();
  await button("Undo").click();
  expect(change).not.toHaveBeenCalled();
  await button("Save").click();
  expect(change).toHaveBeenCalledWith({
    ...board,
    panels: [{ ...panel, view: { mark: "table", panelHeight: 360 } }, board.panels[1]],
  });
});

test("switching to a CPU query keeps the panel dimensions", async () => {
  const change = vi.fn();
  const panel = { id: "a", title: "Events", width: 7 };
  const dashboard: Dashboard = {
    ...board,
    panels: [{ ...panel, sql: "SELECT * FROM logs", view: { mark: "logs", panelHeight: 320 } }],
  };
  render(() => <Editor dashboard={dashboard} source={cloud} change={change} layout />);
  await button("Manage panels").click();
  await button("Edit panel").click();
  await button("CPU profile").click();
  await button("Apply").click();
  await button("Apply layout").click();
  expect(change).toHaveBeenCalledWith({
    ...board,
    panels: [{ ...panel, profile: "cpu", view: { mark: "flame", panelHeight: 320 } }],
  });
});

test("source changes cancel a slow plan and preserve the query", async () => {
  const [source, bind] = createSignal(cloud);
  let resolve!: (response: Response) => void;
  const slow = new Promise<Response>((done) => {
    resolve = done;
  });
  let signal: AbortSignal | null | undefined;
  const fetch = window.fetch;
  vi.spyOn(window, "fetch").mockImplementation((url, init) => {
    if (url !== "/api/query/sql") return fetch(url, init);
    signal = init?.signal;
    return slow;
  });
  render(() => <Editor dashboard={board} source={source()} change={vi.fn()} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  // Opening previews the saved query, which this fetch holds open.
  await button("Stop").click();
  await button("More").click();
  await page.getByRole("menuitem", { name: "Explain" }).click();
  await expect.element(button("Stop")).toBeVisible();
  act(() => bind({ ...cloud, name: "Offline", kind: "capture" }));
  expect(signal?.aborted).toBe(true);
  resolve(new Response("stale plan"));
  await button("Run").click();
  await expect
    .poll(() => document.body.textContent)
    .toContain("SQL requires a telemetry run or a hosted project");
  await expect
    .element(page.getByLabelText("SQL", { exact: true }))
    .toHaveTextContent("SELECT * FROM logs");
  expect(document.body.textContent).not.toContain("stale plan");
});

test("hosted uses the WASM catalog and switches to the run schema without changing SQL", async () => {
  const [source, bind] = createSignal(cloud);
  const fetch = window.fetch;
  const local = vi.fn(() =>
    Response.json({
      tables: [
        {
          name: "spans",
          columns: [{ name: "duration", type: "duration", description: "Local span duration" }],
        },
      ],
      examples: [{ title: "Local spans", sql: "SELECT duration FROM spans" }],
    }),
  );
  vi.spyOn(window, "fetch").mockImplementation((url, init) =>
    url === "/api/run/schema" ? Promise.resolve(local()) : fetch(url, init),
  );
  const root = render(() => <Editor dashboard={board} source={source()} change={vi.fn()} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  const tab = (name: string) => page.getByRole("tab", { name });
  const names = () =>
    Array.from(root.querySelectorAll("nav[aria-label=Tables] button"), (el) => el.textContent);
  await tab("Tables").click();
  await expect
    .poll(names)
    .toEqual(["logs", "spans", "metrics", "histograms", "series", "attributes"]);
  expect(local).not.toHaveBeenCalled();
  expect(root.textContent).toContain("timestamp (ns)");
  await button("metrics").click();
  expect(root.textContent).toContain("float (see unit column)");
  await tab("Examples").click();
  await page.getByRole("button", { name: /^What errors did checkout log/u }).click();
  const sql = page.getByLabelText("SQL", { exact: true });
  await expect
    .poll(() => (sql.element() as HTMLElement).innerText)
    .toContain("FROM logs\nWHERE service = 'checkout'");
  const selected = sql.element().textContent;
  act(() => bind({ ...cloud, kind: "run" }));
  await tab("Tables").click();
  await expect.poll(names).toEqual(["spans"]);
  expect(sql.element().textContent).toBe(selected);
  expect(root.textContent).toContain("duration (ns)Local span duration");
  await tab("Examples").click();
  await page.getByRole("button", { name: /^Local spans/u }).click();
  await expect.element(sql).toHaveTextContent("SELECT duration FROM spans");
  await sql.click();
  await userEvent.keyboard(`${selectAll}SELECT dur`);
  await page.getByRole("option", { name: /duration/u }).click();
  await expect.element(sql).toHaveTextContent("SELECT duration");
});

test("Format preserves literals and comments and undoes in one step", async () => {
  render(() => <Editor dashboard={board} source={cloud} change={vi.fn()} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  const sql = page.getByLabelText("SQL", { exact: true });
  const text = () => (sql.element() as HTMLElement).innerText;
  await sql.click();
  await userEvent.keyboard(
    `${selectAll}SELECT ts,body  FROM logs -- FROM{Enter}WHERE body = 'a  FROM b' LIMIT 5`,
  );
  const original = text();
  await button("Format").click();
  expect(text()).toBe("SELECT ts, body\nFROM logs -- FROM\nWHERE body = 'a  FROM b'\nLIMIT 5");
  await button("Format").click();
  await userEvent.keyboard(undo);
  expect(text()).toBe(original);
});

test("the query keeps its height in a short window", async () => {
  await page.viewport(390, 640);
  render(() => <Editor dashboard={board} source={cloud} change={vi.fn()} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  await page.getByRole("tab", { name: "Tables" }).click();
  const sql = page.getByLabelText("SQL", { exact: true });
  await expect.element(sql).toBeVisible();
  const box = sql.element().closest(".cm-editor")?.parentElement;
  expect(box?.clientHeight).toBeGreaterThanOrEqual(100);
});

test("typing over a multi-line selection leaves no trailing line", async () => {
  render(() => <Editor dashboard={board} source={cloud} change={vi.fn()} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  const sql = page.getByLabelText("SQL", { exact: true });
  const lines = () => Array.from(sql.element().querySelectorAll(".cm-line"), (l) => l.textContent);
  await sql.click();
  await userEvent.keyboard(`${selectAll}SELECT ts{Enter}FROM logs`);
  expect(lines()).toEqual(["SELECT ts", "FROM logs"]);
  await userEvent.keyboard(`${selectAll}SELECT 1`);
  expect(lines()).toEqual(["SELECT 1"]);
});

test("FROM offers only tables and WHERE offers the selected table's columns", async () => {
  const root = render(() => <Editor dashboard={board} source={cloud} change={vi.fn()} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  const sql = page.getByLabelText("SQL", { exact: true });
  await sql.click();
  await page.getByRole("tab", { name: "Tables" }).click();
  await expect.element(button("logs")).toBeVisible();
  await sql.click();
  await userEvent.keyboard(`${selectAll}SELECT * FROM `);
  const options = () =>
    Array.from(
      root.querySelectorAll('[role="listbox"] [role="option"]'),
      (item) => item.textContent,
    ).toSorted();
  await expect
    .poll(options)
    .toEqual(["attributes", "histograms", "logs", "metrics", "series", "spans"]);
  await userEvent.keyboard("lo");
  await expect.poll(options).toEqual(["logs"]);
  await page.getByRole("listbox").getByRole("option", { name: "logs" }).click();
  await expect.element(sql).toHaveTextContent("SELECT * FROM logs");
  await userEvent.keyboard(" WHERE ");
  await expect.poll(options).toContainEqual(expect.stringMatching(/^severity/u));
  expect(options()).not.toContainEqual(expect.stringMatching(/^duration/u));
});
