import { createSignal } from "solid-js";
import { afterEach, expect, test, vi } from "vitest";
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
afterEach(() => {
  refresh([]);
  vi.restoreAllMocks();
  return page.viewport(1280, 800);
});

test("custom controls save typed settings and role mappings without embedding code", async () => {
  const change = vi.fn();
  const mark = "team/trend@1";
  const manifest = {
    id: mark,
    projection: "line",
    options: { scale: 1, grid: true, legend: "CPU" },
  };
  refresh([{ name: "trend", source: `// microscope: ${JSON.stringify(manifest)}` }]);
  render(() => <Editor dashboard={board} source={cloud} change={change} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  await chart(mark).click();
  await page.getByLabelText("time", { exact: true }).fill("ts");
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
  await page.getByRole("combobox", { name: "Query" }).selectOptions("cpu");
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
  await button("Explain").click();
  await expect.element(button("Stop")).toBeVisible();
  act(() => bind({ ...cloud, name: "Offline", kind: "capture" }));
  expect(signal?.aborted).toBe(true);
  resolve(new Response("stale plan"));
  await button("Run").click();
  await expect
    .poll(() => document.body.textContent)
    .toContain("SQL requires a telemetry run or hosted project.");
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
  const titles = () => Array.from(root.querySelectorAll("aside summary"), (el) => el.textContent);
  await expect.poll(titles).toHaveLength(26);
  expect(titles().slice(0, 6)).toEqual([
    "logs",
    "spans",
    "metrics",
    "histograms",
    "series",
    "attributes",
  ]);
  expect(local).not.toHaveBeenCalled();
  expect(root.textContent).toContain("timestamp (ns)");
  expect(root.textContent).toContain("duration (ns)");
  expect(root.textContent).toContain("float (see unit column)");
  const example = page.getByText("What errors did checkout log in the last 15 minutes?");
  await expect.element(example).not.toBeVisible();
  await page.getByText("Tables & examples").click();
  await example.click();
  await button("Use SQL").click();
  const sql = page.getByLabelText("SQL", { exact: true });
  await expect
    .poll(() => (sql.element() as HTMLElement).innerText)
    .toContain("FROM logs\nWHERE service = 'checkout'");
  const selected = sql.element().textContent;
  act(() => bind({ ...cloud, kind: "run" }));
  await expect.poll(titles).toEqual(["spans", "Local spans"]);
  expect(sql.element().textContent).toBe(selected);
  expect(root.textContent).toContain("duration (ns) Local span duration");
  await page.getByText("Local spans").click();
  await button("Use SQL").click();
  await expect.element(sql).toHaveTextContent("SELECT duration FROM spans");
  await sql.click();
  await userEvent.keyboard(`${selectAll}SELECT dur`);
  await page.getByRole("option", { name: /duration/u }).click();
  await expect.element(sql).toHaveTextContent("SELECT duration");
});

test("Format SQL preserves literals and comments and undoes in one step", async () => {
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
  await button("Format SQL").click();
  expect(text()).toBe("SELECT ts, body\nFROM logs -- FROM\nWHERE body = 'a  FROM b'\nLIMIT 5");
  await button("Format SQL").click();
  await userEvent.keyboard(undo);
  expect(text()).toBe(original);
});

test("the query keeps its height in a short window", async () => {
  await page.viewport(390, 640);
  render(() => <Editor dashboard={board} source={cloud} change={vi.fn()} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  await page.getByText("Tables & examples").click();
  const sql = page.getByLabelText("SQL", { exact: true });
  await expect.element(sql).toBeVisible();
  const box = sql.element().closest(".cm-editor")?.parentElement?.parentElement;
  expect(box?.clientHeight).toBeGreaterThanOrEqual(sql.element().clientHeight);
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
  await expect.poll(() => root.querySelectorAll("aside summary").length).toBeGreaterThan(0);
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

test("a missing column leaves raw rows available to repair the view", async () => {
  const fetch = window.fetch;
  vi.spyOn(window, "fetch").mockImplementation((url, init) => {
    if (url === "/api/run/schema")
      return Promise.resolve(Response.json({ tables: [], examples: [] }));
    if (url === "/api/run/query")
      return Promise.resolve(
        Response.json({
          columns: [
            { name: "ts", type: "timestamp" },
            { name: "ms", type: "float" },
          ],
          rows: [[1, 253]],
        }),
      );
    return fetch(url, init);
  });
  render(() => <Editor dashboard={board} source={{ ...cloud, kind: "run" }} change={vi.fn()} />);
  await button("Edit").click();
  await button("Edit panel").first().click();
  const sql = page.getByLabelText("SQL", { exact: true });
  await sql.click();
  await userEvent.keyboard("{Control>}{Enter}{/Control}");
  await expect.element(sql).toHaveTextContent("SELECT * FROM logs");
  await expect.element(page.getByRole("cell", { name: "253" })).toBeVisible();
  await expect.element(page.getByText("Logs can’t draw this query yet")).toBeVisible();
  expect(document.body.textContent).toContain("severity: No column fits");
  await expect.element(page.getByText("✓ ts · timestamp")).toBeVisible();
  await button("Show as Line").click();
  await expect.element(page.getByRole("radio", { name: /^Line/u })).toBeChecked();
  await chart("Table").click();
  await expect.poll(() => document.body.textContent).not.toContain("No column fits");
  await expect.element(page.getByRole("cell", { name: "253" })).toBeVisible();
});
