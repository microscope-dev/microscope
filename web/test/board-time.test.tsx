import { createSignal } from "solid-js";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { page } from "vitest/browser";

import { Board, type Source } from "../src/dashboards/Board";
import type { Dashboard } from "../src/dashboards/model";
import type { Scope } from "../src/dashboards/sql";
import { act, render } from "./render";

const dashboard: Dashboard = {
  version: 1,
  title: "Logs",
  panels: [{ id: "logs", title: "Logs", sql: "SELECT body FROM logs", view: "table", width: 12 }],
};

interface Read {
  from: string;
  to: string;
  signal: AbortSignal | null | undefined;
  answer: (rows: number, status?: number) => void;
}
let reads: Read[] = [];

beforeEach(() => {
  reads = [];
  const real = window.fetch;
  vi.spyOn(window, "fetch").mockImplementation((url, init) => {
    if (url !== "/api/query/sql") return real(url, init);
    const body = String(init?.body);
    const bound = (name: string) => new RegExp(`"${name}":(\\d+)`, "u").exec(body)?.[1] ?? "";
    return new Promise((resolve) => {
      reads.push({
        from: bound("from_ns"),
        to: bound("to_ns"),
        signal: init?.signal,
        answer: (count, status = 200) => {
          const lines = [
            { type: "meta", schema_version: 1, columns: [{ name: "body", type: "string" }] },
            ...Array.from({ length: count }, (_, i) => ({ type: "row", values: [`log ${i}`] })),
          ];
          const text = lines.map((line) => JSON.stringify(line)).join("\n");
          resolve(new Response(status === 200 ? text : "{}", { status }));
        },
      });
    });
  });
});
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const panel = () => page.getByRole("region", { name: "Logs" });
const read = async (index: number) => {
  await expect.poll(() => reads.length).toBe(index + 1);
  const found = reads[index];
  if (!found) throw new Error("no read");
  return found;
};

function setup(initial: Partial<Scope>, initialEvery: number | null = null) {
  const [scope, setScope] = createSignal<Scope>({ org: 1, ...initial });
  const [every, setEvery] = createSignal(initialEvery);
  const source = (): Source => ({ kind: "cloud", name: "", inputs: [], scope: scope() });
  render(() => (
    <Board
      source={source()}
      dashboard={dashboard}
      change={() => {}}
      every={every()}
      zoom={() => {}}
      zoomOut={() => {}}
    />
  ));
  return { setScope: (next: Partial<Scope>) => act(() => setScope({ org: 1, ...next })), setEvery };
}

test("changing the time keeps the old data, dimmed, until the new arrives", async () => {
  const { setScope } = setup({ fromNs: "1000", toNs: "2000" });
  (await read(0)).answer(2);
  await expect.element(panel()).toMatchTextContent(/2 rows/u);
  const mounted = panel().element();

  setScope({ fromNs: "2000", toNs: "3000" });
  const next = await read(1);
  expect([next.from, next.to]).toEqual(["2000", "3000"]);
  await expect.element(panel()).toHaveAttribute("data-stale");
  await expect.element(panel()).toMatchTextContent(/2 rows/u);
  next.answer(3);
  await expect.element(panel()).toMatchTextContent(/3 rows/u);
  await expect.element(panel()).not.toHaveAttribute("data-stale");
  expect(panel().element()).toBe(mounted);
});

test("only the last of several quick changes is shown", async () => {
  const { setScope } = setup({ fromNs: "1000", toNs: "2000" });
  (await read(0)).answer(1);
  await expect.element(panel()).toMatchTextContent(/1 rows/u);
  setScope({ fromNs: "2000", toNs: "3000" });
  const slow = await read(1);
  setScope({ fromNs: "3000", toNs: "4000" });
  (await read(2)).answer(4);
  await expect.element(panel()).toMatchTextContent(/4 rows/u);
  expect(slow.signal?.aborted).toBe(true);
});

test("a failed panel can be retried without a refresh button", async () => {
  setup({ fromNs: "1000", toNs: "2000" });
  (await read(0)).answer(0, 500);
  await page.getByRole("button", { name: "Retry" }).click();
  (await read(1)).answer(5);
  await expect.element(panel()).toMatchTextContent(/5 rows/u);
  await expect.element(page.getByRole("alert")).not.toBeInTheDocument();
});

test("live data is read again on time, not on top of itself, and stops when paused", async () => {
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"], now: 1_800_000_000_000 });
  const { setScope, setEvery } = setup({ seconds: 3600 }, 10_000);
  const first = await read(0);
  vi.advanceTimersByTime(10_000);
  expect(reads).toHaveLength(1);
  first.answer(1);
  await expect.element(panel()).toHaveAttribute("aria-busy", "false");
  vi.advanceTimersByTime(10_000);
  const second = await read(1);
  // The window moved on with the clock.
  expect(BigInt(second.to) - BigInt(first.to)).toBe(20_000_000_000n);
  expect(BigInt(second.to) - BigInt(second.from)).toBe(3_600_000_000_000n);
  // Live reads are not stale: the chart shows what was asked for.
  await expect.element(panel()).not.toHaveAttribute("data-stale");
  second.answer(2);
  await expect.element(panel()).toHaveAttribute("aria-busy", "false");

  act(() => setEvery(null));
  setScope({ seconds: 3600, pausedMs: Date.now() });
  vi.advanceTimersByTime(60_000);
  expect(reads).toHaveLength(2);
  // Going live again after a while reads at once.
  setScope({ seconds: 3600 });
  act(() => setEvery(10_000));
  await read(2);
});

test("a hidden tab reads nothing until it is seen again", async () => {
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"] });
  setup({ seconds: 3600 }, 10_000);
  (await read(0)).answer(1);
  await expect.element(panel()).toHaveAttribute("aria-busy", "false");
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
  vi.advanceTimersByTime(60_000);
  expect(reads).toHaveLength(1);
  hidden.mockReturnValue(false);
  document.dispatchEvent(new Event("visibilitychange"));
  await read(1);
});
