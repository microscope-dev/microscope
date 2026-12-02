import * as fc from "fast-check";
import { describe, expect, test, vi } from "vitest";

import { frameAt, pathOf } from "../src/charts/flame/data";
import type { EngineClient } from "../src/profiler/engine/client";
import {
  type CallTree,
  decodeTree,
  formatChange,
  formatWeight,
  subtreeEnds,
  toFlame,
  type TreeAnswer,
} from "../src/profiler/model";
import { functionRows } from "../src/profiler/panes/FunctionsPane";
import { visibleRows } from "../src/profiler/panes/TreePane";
import { openInEngine } from "../src/profiler/source";
import { profileQuery, SCHEMA, transformsOf, window } from "../src/profiler/state";
import { decode, encode } from "../src/url";

const key = (name: string) => ({ name, kind: "function", module: null, file: null, line: null });

/** main(10) > [parse(6) > [decode(2)], render(4)], as profileTree's columns. */
function columns(base: boolean): { answer: TreeAnswer; payload: Uint8Array } {
  const own = [0, 4, 2, 4];
  const total = [10, 6, 2, 4];
  const keyOf = [0, 1, 2, 3];
  const depth = [0, 1, 2, 1];
  const count = own.length;
  const bytes = new Uint8Array(count * (base ? 40 : 24));
  const view = new DataView(bytes.buffer);
  own.forEach((value, at) => view.setFloat64(at * 8, value, true));
  total.forEach((value, at) => view.setFloat64((count + at) * 8, value, true));
  keyOf.forEach((value, at) => view.setUint32(count * 16 + at * 4, value, true));
  depth.forEach((value, at) => view.setUint32(count * 20 + at * 4, value, true));
  if (base) {
    total.forEach((_, at) => view.setFloat64(count * 24 + at * 8, 0, true));
    total.forEach((value, at) => view.setFloat64(count * 32 + at * 8, value / 2, true));
  }
  return {
    answer: {
      nodes: count,
      weight: 10,
      samples: 10,
      keys: [key("main"), key("parse"), key("decode"), key("render")],
      base: base ? { weight: 5, samples: 5 } : null,
    },
    payload: bytes,
  };
}

describe("call trees", () => {
  test("decode the binary columns in order", () => {
    const { answer, payload } = columns(false);
    const tree = decodeTree(answer, payload);
    expect([...tree.total]).toEqual([10, 6, 2, 4]);
    expect([...tree.own]).toEqual([0, 4, 2, 4]);
    expect([...tree.depth]).toEqual([0, 1, 2, 1]);
    expect(tree.baseTotal).toBeNull();
  });

  test("decode a diff's base columns after the head's", () => {
    const { answer, payload } = columns(true);
    const tree = decodeTree(answer, payload);
    expect([...(tree.baseTotal ?? [])]).toEqual([5, 3, 1, 2]);
    expect(tree.baseWeight).toBe(5);
  });

  test("refuse columns of the wrong size or keys out of range", () => {
    const { answer, payload } = columns(false);
    expect(() => decodeTree(answer, payload.subarray(8))).toThrow(/needs 96 bytes/u);
    expect(() => decodeTree({ ...answer, keys: answer.keys.slice(0, 2) }, payload)).toThrow(
      /names key/u,
    );
  });

  test("become a flamegraph whose children sit inside their parent", () => {
    const tree = decodeTree(columns(false).answer, columns(false).payload);
    const flame = toFlame(tree, "app.usprof");
    expect(flame.count).toBe(5);
    expect(flame.total[0]).toBe(10);
    // parse starts where main starts; render starts after parse.
    expect(flame.start[2]).toBe(0);
    expect(flame.start[4]).toBe(6);
    expect(flame.start[3]).toBe(0);
    expect(pathOf(flame, 3)).toBe("main;parse;decode");
    expect(frameAt(flame, "main;render")).toBe(4);
  });

  test("subtree ends skip whole subtrees", () => {
    expect([...subtreeEnds([0, 1, 2, 1])]).toEqual([4, 3, 3, 4]);
    fc.assert(
      fc.property(fc.array(fc.nat(6), { minLength: 1, maxLength: 40 }), (raw) => {
        // A valid preorder: each depth at most one more than the one before, starting at 0.
        const depth: number[] = [];
        for (const want of raw) {
          depth.push(Math.min(want, (depth.at(-1) ?? -1) + 1));
        }
        const ends = subtreeEnds(depth);
        depth.forEach((at, node) => {
          const end = ends[node] ?? 0;
          expect(end).toBeGreaterThan(node);
          for (let inside = node + 1; inside < end; inside += 1) {
            expect(depth[inside]).toBeGreaterThan(at);
          }
          expect(end === depth.length || (depth[end] ?? 0) <= at).toBe(true);
        });
      }),
    );
  });

  test("show only children of expanded nodes", () => {
    const tree: CallTree = decodeTree(columns(false).answer, columns(false).payload);
    const ends = subtreeEnds(tree.depth);
    const paths = (open: string[]) => visibleRows(tree, new Set(open), ends).map((row) => row.path);
    expect(paths([])).toEqual(["main"]);
    expect(paths(["main"])).toEqual(["main", "main;parse", "main;render"]);
    expect(paths(["main", "main;parse"])).toEqual([
      "main",
      "main;parse",
      "main;parse;decode",
      "main;render",
    ]);
    // An expanded node under a closed one stays hidden.
    expect(paths(["main;parse"])).toEqual(["main"]);
  });
});

describe("top functions", () => {
  const answer = {
    weight: 10,
    keys: [key("main"), key("parse_json"), key("render")],
    rows: [
      { key: 0, own: 0, total: 10, baseOwn: 0, baseTotal: 10 },
      { key: 1, own: 6, total: 6, baseOwn: 1, baseTotal: 1 },
      { key: 2, own: 4, total: 4, baseOwn: 9, baseTotal: 9 },
    ],
    base: { weight: 10, samples: 10 },
  };

  test("sort by self time and filter by name", () => {
    expect(functionRows(answer, "").map((row) => row.name)).toEqual([
      "parse_json",
      "render",
      "main",
    ]);
    expect(functionRows(answer, " PARSE ").map((row) => row.name)).toEqual(["parse_json"]);
  });

  test("give a diff's change in share, in points", () => {
    const [parse, render] = functionRows(answer, "");
    expect(parse?.change).toBeCloseTo(50);
    expect(render?.change).toBeCloseTo(-50);
    expect(formatChange(50)).toBe("+50.0 pts");
    expect(formatChange(-0.01)).toBe("0");
    expect(functionRows({ ...answer, base: null }, "")[0]?.change).toBeNull();
  });

  test("format weights by unit", () => {
    expect(formatWeight(1_500_000_000, "nanoseconds")).toBe("1.5 s");
    expect(formatWeight(2_500_000, "nanoseconds")).toBe("2.5 ms");
    expect(formatWeight(1_234, "samples")).toBe("1,234");
  });
});

describe("the workspace URL", () => {
  test("round-trips windows and refuses bad ones", () => {
    const codec = window();
    expect(codec.parse("100-200")).toEqual({ start: 100, end: 200 });
    expect(codec.parse("200-100")).toBeNull();
    expect(codec.parse("1e3-2")).toBeNull();
    fc.assert(
      fc.property(fc.nat(1e12), fc.integer({ min: 1, max: 1e12 }), (start, span) => {
        const value = { start, end: start + span };
        expect(codec.parse(codec.format(value))).toEqual(value);
      }),
    );
  });

  test("keeps stack filters in order and drops unknown ones", () => {
    const written = encode(SCHEMA, {
      tf: [
        { key: "focus", value: "a" },
        { key: "bogus", value: "b" },
        { key: "merge", value: "c:d" },
        { key: "drop", value: "" },
      ],
    });
    const query = decode(SCHEMA, written);
    expect(transformsOf(query.tf)).toEqual([
      { op: "focus", name: "a" },
      { op: "merge", name: "c:d" },
    ]);
    const back = encode(SCHEMA, { tf: query.tf, g: "line", show: "head" });
    expect(decode(SCHEMA, back).g).toBe("line");
    expect(decode(SCHEMA, back).show).toBe("head");
  });

  test("builds CaptureView's query, with the base over its whole span", () => {
    expect(
      profileQuery({
        profile: "capture-1",
        base: "capture-0",
        granularity: "function",
        transforms: [{ op: "drop", name: "x" }],
        range: { start: 5, end: 9 },
      }),
    ).toEqual({
      profile: "capture-1",
      granularity: "function",
      transforms: [{ op: "drop", name: "x" }],
      range: [5, 9],
      base: { profile: "capture-0" },
    });
  });
});

describe("opening captures in the engine", () => {
  /** An engine that records calls, and an input whose bytes arrive when the test says. */
  function fake() {
    const calls: string[] = [];
    const engine = {
      open: vi.fn((slot: number) => {
        calls.push(`open ${slot}`);
        return Promise.resolve({ value: { bytes: 2, chunks: 1, truncated: false } });
      }),
      query: vi.fn(() => Promise.resolve({ value: { name: "x" }, binary: new Uint8Array() })),
      close: vi.fn((slot: number) => {
        calls.push(`close ${slot}`);
        return Promise.resolve({ value: true });
      }),
    };
    return { calls, engine: engine as unknown as EngineClient };
  }

  function held(name: string) {
    let release: (bytes: ArrayBuffer) => void = () => {};
    let fail: (error: Error) => void = () => {};
    const bytes = new Promise<ArrayBuffer>((resolve, reject) => {
      release = resolve;
      fail = reject;
    });
    return { input: { name, bytes: () => bytes }, release, fail };
  }

  test("leave the engine alone once a newer open started", async () => {
    const { calls, engine } = fake();
    let latest = true;
    const slow = held("slow.usprof");
    const opening = openInEngine(engine, [slow.input], 2, () => latest);
    // The page opened something else while this download was still running.
    latest = false;
    slow.release(new ArrayBuffer(2));
    await expect(opening).rejects.toThrow("a newer capture is opening");
    expect(calls).toEqual([]);
  });

  test("close every slot when one of two captures fails", async () => {
    const { calls, engine } = fake();
    const base = held("base.usprof");
    const head = held("head.usprof");
    const opening = openInEngine(engine, [base.input, head.input], 1, () => true);
    head.release(new ArrayBuffer(2));
    await vi.waitFor(() => expect(calls).toEqual(["open 1"]));
    base.fail(new Error("not a capture"));
    await expect(opening).rejects.toThrow("not a capture");
    expect(calls).toEqual(["open 1", "close 0", "close 1"]);
  });

  test("close the slots an earlier, bigger open left", async () => {
    const { calls, engine } = fake();
    const one = held("one.usprof");
    const opening = openInEngine(engine, [one.input], 2, () => true);
    one.release(new ArrayBuffer(2));
    await expect(opening).resolves.toHaveLength(1);
    expect(calls).toEqual(["open 0", "close 1"]);
  });
});
