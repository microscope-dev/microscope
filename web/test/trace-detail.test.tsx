import { beforeEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { TraceDetail } from "../src/dashboards/trace/TraceDetail";
import { FleetClient } from "../src/fleet/client";
import { type CallTree, EMPTY_TREE } from "../src/profiler/model";
import { expectAccessible, render } from "./render";
import {
  CHECKOUT,
  CHECKOUT_LOGS,
  EPOCH,
  type Logged,
  logRows,
  MS,
  type Recorded,
  spanRows,
} from "./trace-fixture";

const ID = "1234567890abcdef1234567890abcdef";
const WINDOW = { fromNs: String(EPOCH), toNs: String(EPOCH + BigInt(200 * MS)) };

/** Shows a trace as the server would send it. Returns the queries it was asked. */
function open(
  spans: readonly Recorded[] = CHECKOUT,
  logs: readonly Logged[] | Error = CHECKOUT_LOGS,
  props: Partial<Parameters<typeof TraceDetail>[0]> = {},
) {
  const requests: { sql: string; body: string }[] = [];
  const fetch = vi.spyOn(globalThis, "fetch").mockImplementation((_url, init) => {
    const body = String(init?.body);
    const { sql } = JSON.parse(body) as { sql: string };
    requests.push({ sql, body });
    const isLogs = sql.includes("FROM logs");
    if (isLogs && logs instanceof Error) {
      return Promise.resolve(new Response(logs.message, { status: 400 }));
    }
    const { rows } = isLogs && !(logs instanceof Error) ? logRows(logs) : spanRows(spans);
    const columns = rows[0]?.map((_, i) => ({ name: String(i), type: "string" })) ?? [];
    const lines = [
      { type: "meta", schema_version: 1, columns },
      ...rows.map((values) => ({ type: "row", values })),
    ];
    return Promise.resolve(new Response(lines.map((line) => JSON.stringify(line)).join("\n")));
  });
  cleanups.push(() => fetch.mockRestore());
  const change = vi.fn<(id: string) => void>();
  const container = render(() => (
    <div style={{ height: "700px", display: "flex", "flex-direction": "column" }}>
      <TraceDetail scope={{ org: 1, ...WINDOW }} trace={ID} change={change} {...props} />
    </div>
  ));
  return { requests, change, container };
}

const cleanups: (() => void)[] = [];
beforeEach(async () => {
  await page.viewport(1280, 800);
  return () => {
    for (const cleanup of cleanups.splice(0)) cleanup();
  };
});

const row = (name: string | RegExp) => page.getByRole("treeitem", { name });
const panel = () => page.getByRole("region", { name: "Selection" });
const selected = () =>
  document.querySelector('[role="treeitem"][aria-selected="true"]')?.textContent;
const listed = () =>
  [...document.querySelectorAll('[role="treeitem"]')].map((each) => [
    each.getAttribute("aria-level"),
    each.querySelector("span[title]")?.getAttribute("title"),
  ]);
const field = (name: string) =>
  [...document.querySelectorAll("dt")].find((dt) => dt.textContent === name)?.nextElementSibling
    ?.firstElementChild?.textContent;

test("a trace opens on its first error, with what the span carries", async () => {
  const { container } = open();
  await expect.element(row(/check card/u)).toHaveAttribute("aria-selected", "true");
  await expect.element(page.getByRole("heading", { name: "POST /checkout" })).toBeVisible();
  expect(container.textContent).toContain("100 msHTTP 5021 error13 spans4 services");
  await expect.element(panel().getByText("issuer timed out")).toBeVisible();
  await expect
    .element(panel().getByRole("region", { name: "exception" }))
    .toMatchTextContent(/exception at \+91 ms.*TimeoutError.*File "pay.py", line 7/su);
  expect(listed()).toEqual([
    ["1", "POST /checkout"],
    ["2", "POST /reserve"],
    ["3", "SELECT stock"],
    ["2", "POST payments"],
    ["3", "POST /charge"],
    ["4", "check card"],
    ["2", "resize"],
  ]);
  await expectAccessible();
});

test("the service and environment filters of the page do not leave holes in a trace", async () => {
  const { requests } = open(CHECKOUT, CHECKOUT_LOGS, {
    scope: { org: 1, project: 2, service: "shop", environment: "prod", ...WINDOW },
  });
  await expect.element(page.getByRole("button", { name: "Logs 3" })).toBeVisible();
  expect(requests).toHaveLength(2);
  for (const { body } of requests) {
    expect(body).toContain(`"trace_id":"${ID}"`);
    expect(body).toContain(`"from_ns":${EPOCH}`);
    expect(body).toContain('"project":2');
    expect(body).not.toContain('"service":');
    expect(body).not.toContain('"environment":');
  }
});

test("a call and its answer read as one row", async () => {
  const { change } = open();
  await row(/POST \/reserve/u).click();
  expect(change).toHaveBeenLastCalledWith("stock");
  await expect.element(panel()).toMatchTextContent(/stockcalled by shop30 ms at \+2 ms/u);
  expect(field("cart.id")).toBe("c-19");
  expect(field("Time in stock")).toBe("29 ms");
  expect(field("Time outside it")).toBe("1 ms");
  expect(field("server.address")).toBe("stock:80");
  expect(field("service.version")).toBe("2.1");
  expect([field("Span"), field("Caller"), field("Parent"), field("Trace")]).toEqual([
    "stock",
    "call-stock",
    "root",
    ID,
  ]);
  await row(/POST payments/u).click();
  await expect.element(panel().getByText("9 ms before payments started")).toBeVisible();
});

test("a repeated call is one row that opens, and lists what differs", async () => {
  open();
  await row(/SELECT stock/u).click();
  await expect.element(panel()).toMatchTextContent(/SELECT stock ×6stock18 ms one after another/u);
  await panel().getByRole("button", { name: /sku-3/u }).click();
  await expect.poll(() => listed().length).toBe(13);
  expect(field("item.sku")).toBe("sku-3");
});

test("the keyboard walks, folds and opens rows, and E goes to the next error", async () => {
  const second: Recorded = { id: "late", parent: "root", at: 96, for: 1, status: "error" };
  open([...CHECKOUT, second]);
  await row(/check card/u).click();
  await userEvent.keyboard("{ArrowUp}");
  await expect.poll(selected).toContain("POST /charge");
  await userEvent.keyboard("{ArrowLeft}");
  await expect.element(row(/POST \/charge/u)).toHaveAttribute("aria-expanded", "false");
  expect(listed()).toHaveLength(7);
  await userEvent.keyboard("{ArrowLeft}");
  await expect.poll(selected).toContain("POST payments");
  await userEvent.keyboard("{Home}");
  await expect.poll(selected).toContain("POST /checkout");
  await userEvent.keyboard("{End}");
  await expect.poll(selected).toContain("late");
  const tree = document.querySelector('[role="tree"]');
  const active = tree?.getAttribute("aria-activedescendant") ?? "";
  expect(document.querySelector(`#${CSS.escape(active)}`)?.textContent).toContain("late");
  await userEvent.keyboard("e");
  await expect.poll(selected).toContain("check card");
  await userEvent.keyboard("e");
  await expect.poll(selected).toContain("late");
});

test("the service menu filters rows, logs and the count", async () => {
  open();
  await page.getByRole("button", { name: "Service All" }).click();
  const menu = page.getByRole("dialog", { name: "Filter by service" });
  await expect
    .element(menu.getByRole("button", { name: "payments" }))
    .toMatchTextContent(/payments2150%/u);
  await menu.getByRole("searchbox").fill("sto");
  await expect.element(menu.getByRole("button", { name: "payments" })).not.toBeInTheDocument();
  await userEvent.keyboard("{Enter}");
  await expect.element(page.getByRole("button", { name: "Service stock" })).toBeVisible();
  await menu.getByRole("searchbox").fill("");
  await menu.getByRole("button", { name: "images" }).click();
  await userEvent.keyboard("{Escape}");
  await expect.element(page.getByRole("button", { name: "Service 2 selected" })).toBeVisible();
  await expect.element(page.getByText("8 of 13")).toBeVisible();
  expect(listed().map(([, name]) => name)).toEqual([
    "POST /checkout",
    "POST /reserve",
    "SELECT stock",
    "resize",
  ]);
  await expect.poll(selected).toContain("POST /reserve");
  await page.getByRole("button", { name: "Logs 1" }).click();
  await expect.element(page.getByText("reserved 6 items")).toBeVisible();
  await page.getByRole("button", { name: "Clear" }).click();
  await expect.element(page.getByRole("button", { name: "Logs 3" })).toBeVisible();
  await expect.element(page.getByText("shutting down")).toBeVisible();
});

test("search and the checkboxes narrow the rows, and going to a hidden span clears them", async () => {
  open();
  const search = page.getByRole("searchbox", { name: "Find a span or value" });
  await search.fill("sku-4");
  await expect.poll(selected).toContain("SELECT stock");
  expect(field("item.sku")).toBe("sku-4");
  await expect.element(page.getByText("1 of 13")).toBeVisible();
  await search.fill("nothing like it");
  await expect.element(page.getByText("No matching spans")).toBeVisible();
  await search.fill("");
  await page.getByRole("checkbox", { name: "Critical path only" }).click();
  await expect.element(row(/resize/u)).not.toBeInTheDocument();
  await page.getByRole("checkbox", { name: "Critical path only" }).click();
  await page.getByRole("checkbox", { name: "Errors only" }).click();
  await expect.element(page.getByText("4 of 13")).toBeVisible();
  await page.getByTitle("POST /reserve, stock, 500 µs").first().click();
  await expect.poll(selected).toContain("POST /reserve");
  await expect.element(page.getByRole("checkbox", { name: "Errors only" })).not.toBeChecked();
});

test("logs open the span that wrote them, and show what they carry", async () => {
  open();
  await page.getByRole("button", { name: "Logs 3" }).click();
  const list = page.getByRole("region", { name: "Logs" });
  await expect.element(list.getByRole("button", { name: /shutting down/u })).toBeDisabled();
  await list.getByRole("button", { name: /reserved 6 items/u }).click();
  await expect.element(panel().getByRole("heading", { name: "POST /reserve" })).toBeVisible();
  await list.getByRole("button", { name: /issuer did not answer/u }).click();
  await panel().getByRole("tab", { name: "Logs 1" }).click();
  await expect
    .element(panel())
    .toMatchTextContent(/\+90 msERRORissuer did not answerissuer.id iss-7/u);
});

test("dragging across the timeline zooms in, and a double click zooms out", async () => {
  open();
  await expect.element(page.getByText("80 ms", { exact: true })).toBeVisible();
  const bar = row(/check card/u).element().lastElementChild as HTMLElement;
  const { left, top, width } = bar.getBoundingClientRect();
  const point = (at: number, type: string) =>
    bar.dispatchEvent(
      new PointerEvent(type, {
        bubbles: true,
        isPrimary: true,
        pointerId: 1,
        button: 0,
        clientX: left + at * width,
        clientY: top + 4,
      }),
    );
  vi.spyOn(bar, "setPointerCapture").mockImplementation(() => {});
  point(0.4, "pointerdown");
  point(0.45, "pointermove");
  point(0.5, "pointermove");
  point(0.5, "pointerup");
  await expect.element(page.getByText("46 ms", { exact: true })).toBeVisible();
  await expect.element(page.getByRole("button", { name: "Reset zoom" })).toBeVisible();
  bar.dispatchEvent(new MouseEvent("dblclick", { bubbles: true }));
  await expect.element(page.getByText("80 ms", { exact: true })).toBeVisible();
  await expect.element(page.getByRole("button", { name: "Reset zoom" })).not.toBeInTheDocument();
});

test("a long trace draws only the rows on screen, starting at the linked span", async () => {
  const many = Array.from({ length: 3000 }, (_, i) => ({
    id: `s${i}`,
    ...(i ? { parent: "s0" } : {}),
    at: i,
    for: i ? 1 : 3000,
    name: `step ${i}`,
  }));
  open(many, [], { span: "s2000" });
  await expect.element(row(/step 2000/u)).toBeInViewport();
  expect(document.querySelectorAll('[role="treeitem"]').length).toBeLessThan(60);
  await userEvent.click(row(/step 2000/u));
  await userEvent.keyboard("{Home}");
  await expect.element(row(/^step 0\b/u)).toBeInViewport();
});

/** Answers CPU queries with 40 ms in `charge`, for those the filters let through. */
function sampled(matches: (filters: Record<string, string>, wide: boolean) => boolean) {
  const tree: CallTree = {
    ...EMPTY_TREE,
    count: 1,
    own: Float64Array.of(40 * MS),
    total: Float64Array.of(40 * MS),
    key: Uint32Array.of(0),
    depth: Uint32Array.of(0),
    keys: [{ name: "charge", kind: "function", module: null, file: "/srv/pay.py", line: 7 }],
    weight: 40 * MS,
  };
  const query = vi.spyOn(FleetClient.prototype, "query").mockImplementation((_name, request) => {
    const { filters, time_range: range } = (request as { scope: Sampled }).scope;
    const named = Object.fromEntries(filters.map((each) => [each.dimension, each.value]));
    const found = matches(named, range.start_time === EPOCH);
    return Promise.resolve({
      tree: found ? tree : EMPTY_TREE,
      samples: found ? 1 : 0,
      gaps: [],
      locked: false,
      coarse: false,
      truncated: false,
      unit: "nanoseconds",
      newestDataNs: null,
    } as never);
  });
  cleanups.push(() => query.mockRestore());
  return query;
}
interface Sampled {
  filters: { dimension: string; value: string }[];
  time_range: { start_time: bigint; end_time: bigint };
}

async function openCpu(name: RegExp) {
  open(CHECKOUT, CHECKOUT_LOGS, {
    scope: { org: 1, project: 2, service: "shop", environment: "prod", ...WINDOW },
  });
  await row(name).click();
  await panel().getByRole("tab", { name: "CPU" }).click();
}

test("the CPU tab reads the span's own process", async () => {
  const query = sampled((filters) => filters["process.pid"] === "77");
  await openCpu(/POST \/charge/u);
  await expect.element(page.getByText("40 ms in this process during this span")).toBeVisible();
  expect(query).toHaveBeenCalledTimes(1);
  expect(query.mock.calls[0]?.[1]).toMatchObject({
    scope: {
      org_id: 1,
      project_ids: [2],
      filters: [
        { dimension: "service.name", value: "payments" },
        { dimension: "host.name", value: "box-1" },
        { dimension: "process.pid", value: "77" },
      ],
      time_range: { start_time: EPOCH + BigInt(44 * MS), end_time: EPOCH + BigInt(94 * MS) },
    },
  });
});

test("the CPU tab falls back to the service on its machine when no sample knows the process", async () => {
  sampled((filters) => !("process.pid" in filters));
  await openCpu(/POST \/charge/u);
  await expect.element(page.getByText("40 ms in payments on box-1 during this span")).toBeVisible();
});

test("an idle process is not shown another one's CPU", async () => {
  sampled((filters, wide) => !("process.pid" in filters) || wide);
  await openCpu(/POST \/charge/u);
  await expect.element(page.getByText("No CPU samples")).toBeVisible();
});

test("a span without a process asks for its service, and says when nothing ran", async () => {
  const query = sampled(() => false);
  await openCpu(/resize/u);
  await expect.element(page.getByText("No CPU samples")).toBeVisible();
  expect(query).toHaveBeenCalledTimes(1);
});

test("the divider resizes the details with the mouse and keys, and remembers", async () => {
  localStorage.removeItem("microscope-trace-panel");
  cleanups.push(() => localStorage.removeItem("microscope-trace-panel"));
  const divider = page.getByRole("separator", { name: "Resize details" });
  const width = () => Math.round(panel().element().getBoundingClientRect().width);
  const { container } = open();
  await expect.poll(width).toBe(370);
  const from = Number(divider.element().getAttribute("aria-valuenow"));

  const edge = panel().element().getBoundingClientRect().left;
  const waterfall = page.getByRole("region", { name: "Waterfall" });
  const { left } = waterfall.element().getBoundingClientRect();
  await userEvent.dragAndDrop(divider, waterfall, {
    sourcePosition: { x: 3, y: 200 },
    targetPosition: { x: edge - left - 100, y: 200 },
  });
  await expect.poll(() => Math.abs(width() - 470)).toBeLessThan(4);
  expect(Number(divider.element().getAttribute("aria-valuenow"))).toBeLessThan(from);

  const dragged = width();
  (divider.element() as HTMLElement).focus();
  await userEvent.keyboard("{ArrowRight}");
  await expect.poll(width).toBe(dragged - 20);
  container.remove();
  open();
  await expect.poll(width).toBe(dragged - 20);

  // Neither side can be squeezed out, in this window or a smaller one.
  (divider.element() as HTMLElement).focus();
  await userEvent.keyboard("{Shift>}{ArrowRight>9/}{/Shift}");
  await expect.poll(width).toBe(300);
  await userEvent.keyboard("{Shift>}{ArrowLeft>20/}{/Shift}");
  const beside = () => Math.round(waterfall.element().getBoundingClientRect().width);
  await expect.poll(beside).toBe(420);
  const widest = width();
  const times = [...document.querySelectorAll('[class*="ruler"] span')].map((each) =>
    each.getBoundingClientRect(),
  );
  expect(times.length).toBeGreaterThan(1);
  for (const [i, time] of times.slice(1).entries()) {
    expect(time.left).toBeGreaterThan((times[i]?.right ?? Infinity) + 4);
  }
  await page.viewport(1000, 800);
  await expect.poll(beside).toBe(420);
  await page.viewport(1280, 800);
  await expect.poll(width).toBe(widest);

  await divider.dblClick();
  await expect.poll(width).toBe(370);
  await expectAccessible();
});

test("the span names can be widened, and start at a share of the room", async () => {
  const key = "microscope-trace-names";
  localStorage.removeItem(key);
  cleanups.push(() => localStorage.removeItem(key));
  const divider = page.getByRole("separator", { name: "Resize names" });
  const waterfall = page.getByRole("region", { name: "Waterfall" });
  const box = (find: { element(): Element }) => find.element().getBoundingClientRect();
  const width = () =>
    Math.round(
      row(/check card/u)
        .element()
        .firstElementChild?.getBoundingClientRect().width ?? 0,
    );
  const { container } = open();
  await expect.element(row(/check card/u)).toBeVisible();
  const usual = () => Math.round(box(waterfall).width * 0.42);
  await expect.poll(() => Math.abs(width() - usual())).toBeLessThan(2);

  const start = usual();
  await userEvent.dragAndDrop(divider, waterfall, {
    sourcePosition: { x: 3, y: 200 },
    targetPosition: { x: box(divider).left - box(waterfall).left + 3 + 80, y: 200 },
  });
  await expect.poll(() => Math.abs(width() - start - 80)).toBeLessThan(4);
  // The ruler and the bars moved together, and the drag did not zoom.
  const ruler = document.querySelector('[class*="ruler"]')?.getBoundingClientRect();
  const bars = row(/check card/u)
    .element()
    .lastElementChild?.getBoundingClientRect();
  expect(ruler?.left).toBe(bars?.left);
  expect(ruler?.right).toBe(bars?.right);
  expect(document.body.textContent).not.toContain("Reset zoom");

  const dragged = width();
  (divider.element() as HTMLElement).focus();
  await userEvent.keyboard("{ArrowRight}");
  await expect.poll(width).toBe(dragged + 20);
  container.remove();
  open();
  await expect.element(row(/check card/u)).toBeVisible();
  await expect.poll(width).toBe(dragged + 20);

  (divider.element() as HTMLElement).focus();
  await userEvent.keyboard("{Shift>}{ArrowLeft>9/}{/Shift}");
  await expect.poll(width).toBe(180);
  await userEvent.keyboard("{Shift>}{ArrowRight>20/}{/Shift}");
  await expect.poll(() => Math.round(box(waterfall).width) - width()).toBe(240);

  await divider.dblClick();
  await expect.poll(() => Math.abs(width() - usual())).toBeLessThan(2);
  expect(localStorage.getItem(key)).toBeNull();
  await expectAccessible();

  await page.viewport(390, 844);
  await expect.element(divider).not.toBeInTheDocument();
});

test("missing spans, missing traces and failed logs say so", async () => {
  const { container } = open([{ id: "a", parent: "gone", at: 0, for: 5 }], new Error("no"));
  await expect.element(page.getByText("Incomplete trace")).toBeVisible();
  await page.getByRole("button", { name: "Logs", exact: true }).click();
  await expect.element(page.getByText("Cannot load logs")).toBeVisible();
  container.remove();
  open([]);
  await expect
    .element(page.getByText("No spans for this trace in the selected window"))
    .toBeVisible();
});

test("a phone stacks the panel under the rows without scrolling sideways", async () => {
  await page.viewport(390, 844);
  open();
  await expect.element(row(/check card/u)).toBeVisible();
  const tree = document.querySelector('[role="tree"]')?.getBoundingClientRect();
  const side = panel().element().getBoundingClientRect();
  expect(side.top).toBeGreaterThanOrEqual(tree?.bottom ?? Infinity);
  expect(document.documentElement.scrollWidth).toBeLessThanOrEqual(390);
});
