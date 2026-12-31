import * as fc from "fast-check";
import { afterEach, describe, expect, test, vi } from "vitest";

import {
  columnWindow,
  heatmapRows,
  runs,
  threadSpans,
  timelineRows,
  zoneSpans,
} from "../src/profiler/lanes";
import { shownLines } from "../src/profiler/panes/SourcePane";
import { localSources } from "../src/profiler/sources";

const thread = { row: 0, pid: 1, tid: 4242, name: "shop", samples: 1, weight: 1 };

describe("timeline lanes", () => {
  test("merge busy neighbor buckets into one span, in nanoseconds", () => {
    const spans = runs([0, 3, 1, 0, 2], [0, 5e6], "running", "shop", "ok");
    expect(spans.map((span) => [span.startNs, span.endNs])).toEqual([
      [1e6, 3e6],
      [4e6, 5e6],
    ]);
  });

  test("cover exactly the busy buckets", () => {
    fc.assert(
      fc.property(fc.array(fc.nat(3), { maxLength: 40 }), (values) => {
        const spans = runs(values, [0, values.length * 1e6], "x", "shop", "ok");
        const covered = spans.reduce((sum, span) => sum + (span.endNs - span.startNs) / 1e6, 0);
        expect(covered).toBeCloseTo(values.filter((value) => value > 0).length);
        for (const [at, span] of spans.entries()) {
          expect(span.endNs).toBeGreaterThan(span.startNs);
          expect(span.startNs).toBeGreaterThan(spans[at - 1]?.endNs ?? -1);
        }
      }),
    );
  });

  test("name a thread's spans and include syscall waits for dashboard timeline rows", () => {
    const spans = threadSpans(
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
    expect(spans.map((s) => [s.service, s.name, s.startNs, s.endNs])).toEqual([
      ["shop (4242)", "running", 0, 1e6],
      ["shop (4242)", "blocked", 1e6, 2e6],
      ["shop (4242)", "futex", 1e6, 2e6],
    ]);
    const table = timelineRows(spans);
    expect(table.kind).toBe("rows");
    expect(table.rows).toHaveLength(3);
  });

  test("decode zone columns into spans per thread", () => {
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
    const spans = zoneSpans({ range: [0, 5e6], blocks: n, names: ["request", "db_query"] }, bytes, [
      thread,
    ]);
    expect(spans.map((s) => [s.service, s.name, s.startNs, s.endNs])).toEqual([
      ["shop (4242) zones", "request", 1e6, 2e6],
      ["shop (4242) zones", "db_query", 3e6, 4e6],
    ]);
    expect(zoneSpans({ range: [0, 1], blocks: n, names: [] }, bytes.subarray(1), [])).toEqual([]);
  });

  test("name spans by thread row when the summary skips idle threads", () => {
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
    const spans = threadSpans({ range: [0, 1e6], lanes: [lane(0), lane(1), lane(2)] }, threads);
    expect(spans.map((each) => each.service)).toEqual(["thread 0", "worker (1001)", "thread 1002"]);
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

  test("emits non-empty time/bucket/count rows and maps back to heatmap columns", () => {
    const { rows, cols } = heatmapRows(answer);
    expect(rows.rows).toEqual([
      ["0", 2, 5],
      ["1000000", 4, 2],
    ]);
    expect(cols).toEqual([0, 1]);
    expect(heatmapRows({ ...answer, counts: [0, 0, 0, 0] }).rows.rows).toHaveLength(0);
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
    await expect(localSources()("/x.rs")).rejects.toThrow("Microscope is not running");
    await expect(localSources()("x.rs")).rejects.toThrow("not an absolute path");
  });
});
