import * as fc from "fast-check";
import { afterEach, describe, expect, test, vi } from "vitest";

import {
  columnWindow,
  latencyGrid,
  runs,
  threadLanes,
  windowOf,
  zoneLanes,
} from "../src/profiler/lanes";
import { shownLines } from "../src/profiler/panes/SourcePane";
import { localSources } from "../src/profiler/sources";

const thread = { row: 0, pid: 1, tid: 4242, name: "shop", samples: 1, weight: 1 };

describe("timeline lanes", () => {
  test("merge busy neighbor buckets into one span, in milliseconds", () => {
    const spans = runs([0, 3, 1, 0, 2], [0, 5e6], "running", 1, 0);
    expect(spans.map((span) => [span.start, span.end])).toEqual([
      [1, 3],
      [4, 5],
    ]);
  });

  test("cover exactly the busy buckets", () => {
    fc.assert(
      fc.property(fc.array(fc.nat(3), { maxLength: 40 }), (values) => {
        const spans = runs(values, [0, values.length * 1e6], "x", 1, 0);
        const covered = spans.reduce((sum, span) => sum + span.end - span.start, 0);
        expect(covered).toBeCloseTo(values.filter((value) => value > 0).length);
        for (const [at, span] of spans.entries()) {
          expect(span.end).toBeGreaterThan(span.start);
          expect(span.start).toBeGreaterThan(spans[at - 1]?.end ?? -1);
        }
      }),
    );
  });

  test("name a thread's lane and put syscall waits under its work", () => {
    const [lane] = threadLanes(
      {
        range: [0, 2e6],
        lanes: [
          {
            thread: 0,
            weights: [1, 0],
            blocked: [0, 1],
            preempted: [],
            syscalls: [],
            failed: [],
            waits: [{ call: "futex", start: 1e6, end: 2e6 }],
          },
        ],
      },
      [thread],
    );
    expect(lane?.label).toBe("shop (4242)");
    expect(lane?.names).toEqual(["running", "blocked", "futex"]);
    expect(lane?.rows.length).toBe(5);
  });

  test("decode zone columns into one lane a thread", () => {
    const n = 2;
    const bytes = new Uint8Array(n * (5 * 8 + 6 * 4));
    const view = new DataView(bytes.buffer);
    const f64 = [
      [1e6, 3e6],
      [2e6, 4e6],
    ];
    f64.forEach((column, c) =>
      column.forEach((v, at) => view.setFloat64((c * n + at) * 8, v, true)),
    );
    // thread, depth, name
    const u32 = [
      [0, 0],
      [0, 1],
      [0, 1],
    ];
    u32.forEach((column, c) =>
      column.forEach((v, at) => view.setUint32(5 * 8 * n + (c * n + at) * 4, v, true)),
    );
    const lanes = zoneLanes({ range: [0, 5e6], blocks: n, names: ["request", "db_query"] }, bytes, [
      thread,
    ]);
    expect(lanes.map((lane) => lane.label)).toEqual(["shop (4242) zones"]);
    expect([...(lanes[0]?.start ?? [])]).toEqual([1, 3]);
    expect(lanes[0]?.names).toEqual(["request", "db_query"]);
    expect(lanes[0]?.rows.length).toBe(2);

    expect(zoneLanes({ range: [0, 1], blocks: n, names: [] }, bytes.subarray(1), [])).toEqual([]);
  });

  test("name lanes by thread row when the summary skips idle threads", () => {
    // Row 0 made only syscalls, so the summary lists rows 1 and 2 alone.
    const threads = [
      { ...thread, row: 1, tid: 1001, name: "worker" },
      { ...thread, row: 2, tid: 1002, name: "" },
    ];
    const lane = (row: number) => ({
      thread: row,
      weights: [1],
      blocked: [],
      preempted: [],
      syscalls: [],
      failed: [],
      waits: [],
    });
    const lanes = threadLanes({ range: [0, 1e6], lanes: [lane(0), lane(1), lane(2)] }, threads);
    expect(lanes.map((each) => each.label)).toEqual(["thread 0", "worker (1001)", "thread 1002"]);
  });

  test("turn a brush into a window of whole nanoseconds, either way round", () => {
    expect(windowOf({ x0: 2.5, x1: 1 })).toEqual({ start: 1e6, end: 2.5e6 });
    expect(windowOf({ x0: -1, x1: 1 })).toEqual({ start: 0, end: 1e6 });
    expect(windowOf({ x0: 1, x1: 1 })).toBeNull();
    expect(windowOf(null)).toBeNull();
  });
});

describe("the latency heatmap", () => {
  const answer = {
    start: 0,
    width: 1e6,
    rows: 4,
    // Two columns of four buckets; only buckets 1 and 2 hold calls.
    counts: [0, 5, 0, 0, 0, 0, 2, 0],
    most: 5,
  };

  test("keeps the buckets from fastest to slowest call, slowest on top", () => {
    const grid = latencyGrid(answer);
    expect(grid.rows).toBe(2);
    expect(grid.cols).toBe(2);
    expect([...grid.values]).toEqual([0, 2, 5, 0]);
    expect(grid.rowLabels).toEqual(["< 4 ns", "< 2 ns"]);
    expect(
      latencyGrid({ ...answer, rows: 30, counts: [...Array.from({ length: 29 }, () => 0), 1] })
        .rowLabels,
    ).toEqual(["< 537 ms"]);
    expect(latencyGrid({ ...answer, counts: [0, 0, 0, 0] }).rows).toBe(0);
  });

  test("picks a column's window", () => {
    expect(columnWindow(answer, 1)).toEqual({ start: 1e6, end: 2e6 });
  });
});

describe("source lines", () => {
  test("show context around the costly lines, marking them", () => {
    const text = Array.from({ length: 20 }, (_, at) => `line ${at + 1}`);
    const shown = shownLines([[10, 1, 2]], text);
    expect(shown.map((line) => line.line)).toEqual([7, 8, 9, 10, 11, 12, 13]);
    expect(shown.filter((line) => line.marked).map((line) => line.text)).toEqual(["line 10"]);
  });

  test("show context around each costly line, not every line between them", () => {
    const text = Array.from({ length: 50_000 }, (_, at) => `line ${at + 1}`);
    const shown = shownLines(
      [
        [10, 1, 1],
        [12, 1, 1],
        [49_000, 2, 2],
      ],
      text,
    );
    expect(shown.map((line) => line.line)).toEqual([
      7, 8, 9, 10, 11, 12, 13, 14, 15, 48_997, 48_998, 48_999, 49_000, 49_001, 49_002, 49_003,
    ]);
    expect(shown.filter((line) => line.gap).map((line) => line.line)).toEqual([48_997]);
  });

  test("keep costly lines past the end of a file that changed since the capture", () => {
    const text = ["fn main() {", "}"];
    const shown = shownLines(
      [
        [2, 1, 1],
        [40, 5, 5],
      ],
      text,
    );
    expect(shown.map((line) => [line.line, line.text, line.own])).toEqual([
      [1, "fn main() {", 0],
      [2, "}", 1],
      [40, null, 5],
    ]);
    expect(shownLines([[40, 5, 5]], []).map((line) => [line.line, line.text])).toEqual([
      [40, null],
    ]);
  });

  test("show only the costly lines when the file was not read", () => {
    expect(
      shownLines(
        [
          [7, 3, 3],
          [8, 1, 1],
        ],
        null,
      ).map((line) => [line.line, line.text]),
    ).toEqual([
      [7, null],
      [8, null],
    ]);
  });
});

describe("reading sources from microscope web", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  const answer = (status: number, body: string, type = "text/plain; charset=utf-8") =>
    new Response(body, { status, headers: { "content-type": type } });

  test("reads a file once and splits its lines", async () => {
    const fetch = vi.fn(() => Promise.resolve(answer(200, "a\nb\r\nc")));
    vi.stubGlobal("fetch", fetch);
    const read = localSources();
    expect(await read("/src/a b.rs")).toEqual(["a", "b", "c"]);
    await read("/src/a b.rs");
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(fetch.mock.calls[0]).toEqual([
      "/api/source/src/a%20b.rs",
      { credentials: "same-origin" },
    ]);
  });

  test("says why a file cannot be shown", async () => {
    vi.stubGlobal("fetch", () => Promise.resolve(answer(404, "gone")));
    await expect(localSources()("/gone.rs")).rejects.toThrow(
      "/gone.rs does not exist on this machine",
    );
    vi.stubGlobal("fetch", () =>
      Promise.resolve(answer(403, "a viewer reads only the sources under x")),
    );
    await expect(localSources()("/etc/x")).rejects.toThrow("a viewer reads only");
    vi.stubGlobal("fetch", () => Promise.resolve(answer(200, "<!doctype html>", "text/html")));
    await expect(localSources()("/x.rs")).rejects.toThrow("does not serve source files");
    vi.stubGlobal("fetch", () => Promise.reject(new TypeError("offline")));
    await expect(localSources()("/x.rs")).rejects.toThrow("microscope web is not running");
    await expect(localSources()("x.rs")).rejects.toThrow("not an absolute path");
  });
});
