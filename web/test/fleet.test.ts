import { readFileSync } from "node:fs";
import * as path from "node:path";

import * as fc from "fast-check";
import { describe, expect, test, vi } from "vitest";

import { onUnauthorized } from "../src/api";
import { FleetClient, type WorkerLike } from "../src/fleet/client";
import { decodeColumns } from "../src/fleet/columns";
import { describeState, following } from "../src/fleet/live";
import {
  answerOf,
  closeSteps,
  buffersOf,
  formatValue,
  highest,
  poolMax,
  type QueryKind,
  windowOf,
} from "../src/fleet/model";
import type { FromWorker } from "../src/fleet/protocol";
import { SseParser } from "../src/fleet/sse";
import { followStream, type StreamMessage } from "../src/fleet/stream";

// Each .bin is services' columns::encode (services 6626a72) of the .json beside it.
const FIXTURES: readonly [string, QueryKind][] = [
  ["flame", "flame"],
  ["over-time", "over_time"],
  ["by-machine", "by_machine"],
];

const fixture = (name: string) => path.join(import.meta.dirname, "fixtures", "fleet", name);
const json = (name: string) => JSON.parse(readFileSync(fixture(`${name}.json`), "utf8")) as unknown;
const binary = (name: string) => {
  const bytes = readFileSync(fixture(`${name}.bin`));
  return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer;
};

/** Typed arrays as their bytes, so -0, NaN, and rounding all have to match exactly. */
function bits(value: unknown): unknown {
  if (ArrayBuffer.isView(value)) {
    return [
      value.constructor.name,
      ...new Uint8Array(value.buffer, value.byteOffset, value.byteLength),
    ];
  }
  if (Array.isArray(value)) {
    return value.map((each) => bits(each));
  }
  if (typeof value === "object" && value !== null) {
    return Object.fromEntries(Object.entries(value).map(([key, each]) => [key, bits(each)]));
  }
  return value;
}

describe("columnar answers", () => {
  test.each(FIXTURES)("%s reads the same as its JSON, bit for bit", (name, kind) => {
    const fromJson = answerOf(kind, json(name));
    const fromColumns = answerOf(kind, decodeColumns(binary(name)));
    expect(bits(fromColumns)).toStrictEqual(bits(fromJson));
  });

  test("values that JSON loses or mangles come through", () => {
    const flame = answerOf("flame", decodeColumns(binary("flame")));
    expect([...flame.tree.total]).toStrictEqual([
      1_000_000_000.5, 400_000_000.5, 600_000_000, 599_999_999.9,
    ]);
    expect([...flame.tree.key]).toStrictEqual([0, 1, 1, 2]);
    expect([...(flame.tree.baseTotal ?? [])]).toStrictEqual([6, 1, 5, 3]);
    expect(flame.tree.keys[0]).toStrictEqual({
      name: "main",
      kind: "function",
      module: "/bin/app",
      file: "main.rs",
      line: 12,
    });
    expect(flame.gaps).toHaveLength(1);

    const over = answerOf("over_time", decodeColumns(binary("over-time")));
    expect(over.series.map((each) => each.display)).toStrictEqual(["v1", "v2 (canary)"]);
    expect(Object.is(over.series[1]?.values[1], -0)).toBe(true);
    expect(over.series[1]?.values[0]).toBe(5e-324);
    expect(over.compareSeries?.[0]?.values).toStrictEqual(new Float64Array([1, 2, 3]));
    // Nanosecond stamps past 2^53 round to the same milliseconds JSON.parse gives.
    expect(over.timesMs[0]).toBe(Number(1_796_247_240_000_000_001n) / 1e6);

    const machines = answerOf("by_machine", decodeColumns(binary("by-machine")));
    expect(machines.machines.map((each) => [...each.values])).toStrictEqual([
      [1, 2],
      [0.25, 0.125],
    ]);
    // One buffer moves to the page for all of it.
    expect(new Set(machines.machines.map((each) => each.values.buffer)).size).toBe(1);
  });

  test("every typed array in an answer is found for transfer", () => {
    const flame = answerOf("flame", decodeColumns(binary("flame")));
    const buffers = buffersOf(flame);
    for (const column of [flame.tree.own, flame.tree.depth, flame.tree.baseOwn]) {
      expect(buffers).toContain(column?.buffer);
    }
  });

  test("malformed answers throw instead of drawing", () => {
    const good = new Uint8Array(binary("flame"));
    const cut = (bytes: Uint8Array) => bytes.slice().buffer;
    expect(() => decodeColumns(cut(good.subarray(0, 11)))).toThrow("not a columnar");
    const badMagic = good.slice();
    badMagic[0] = 0x4e;
    expect(() => decodeColumns(badMagic.buffer)).toThrow("not a columnar");
    const longHeader = good.slice();
    new DataView(longHeader.buffer).setUint32(8, 1 << 20, true);
    expect(() => decodeColumns(longHeader.buffer)).toThrow("header runs past");
    expect(() => decodeColumns(cut(good.subarray(0, good.length - 8)))).toThrow("runs past");
    const extra = new Uint8Array(good.length + 8);
    extra.set(good);
    expect(() => decodeColumns(extra.buffer)).toThrow("bytes follow");
  });

  test("answers that do not add up are refused", () => {
    const flame = json("flame") as Record<string, unknown>;
    expect(() => answerOf("flame", { ...flame, key: [0, 1, 1, 9] })).toThrow("key 9");
    expect(() => answerOf("flame", { ...flame, depth: [0, 1] })).toThrow("depth");
    expect(() => answerOf("flame", { ...flame, baseOwn: [1, 2] })).toThrow("baseOwn");
    expect(() => answerOf("flame", { ...flame, baseTotal: [1, 2, 3, 4, 5] })).toThrow("baseTotal");
    const over = json("over-time") as Record<string, unknown>;
    expect(() => answerOf("over_time", { ...over, timestampsNs: [1] })).toThrow("values for 1");
  });

  test("any corruption of an answer is caught or decodes, never crashes", () => {
    const good = new Uint8Array(binary("over-time"));
    fc.assert(
      fc.property(
        fc.array(fc.tuple(fc.nat(good.length - 1), fc.integer({ min: 0, max: 255 })), {
          maxLength: 4,
        }),
        fc.nat(good.length),
        (flips, keep) => {
          const bytes = good.slice(0, keep);
          for (const [at, value] of flips) {
            if (at < bytes.length) {
              bytes[at] = value;
            }
          }
          try {
            answerOf("over_time", decodeColumns(bytes.buffer));
          } catch (error) {
            expect(error).toBeInstanceOf(Error);
          }
        },
      ),
    );
  });
});

const encoder = new TextEncoder();

describe("event stream parser", () => {
  test("reads events however lines end and whatever they hold", () => {
    const parser = new SseParser();
    const text =
      ': hello\r\nevent: pane\r\ndata: {"a":1}\r\n\r\n' +
      "data: one\rdata: two\r\rid: 3\nretry: 9\nevent: status\ndata\n\n" +
      "event: lonely\n\n";
    expect(parser.push(encoder.encode(text))).toStrictEqual([
      { event: "pane", data: '{"a":1}' },
      { event: "message", data: "one\ntwo" },
      { event: "status", data: "" },
    ]);
  });

  test("any chunking gives the same events, even mid character, mid CRLF, or empty", () => {
    const text = 'event: pane\r\ndata: {"name":"naïve_🦀"}\r\n\r\nevent: status\rdata: x\r\r';
    const bytes = encoder.encode(text);
    const whole = new SseParser().push(bytes);
    expect(whole).toHaveLength(2);
    fc.assert(
      fc.property(fc.uniqueArray(fc.integer({ min: 1, max: bytes.length - 1 })), (cuts) => {
        const parser = new SseParser();
        const at = [0, ...cuts.toSorted((a, b) => a - b), bytes.length];
        // An empty chunk after each one lands between a CR and its LF too.
        const events = at
          .slice(1)
          .flatMap((end, index) =>
            parser.push(bytes.subarray(at[index], end)).concat(parser.push(new Uint8Array(0))),
          );
        expect(events).toStrictEqual(whole);
      }),
    );
  });
});

const FAST = { initialDelayMs: 1, maxDelayMs: 4, idleMs: 200 };

const paneEvent = (id: string) =>
  `event: pane\ndata: ${JSON.stringify({
    id,
    kind: "flame",
    serverTimeNs: 5,
    newestDataNs: 4,
    data: json("flame"),
  })}\n\n`;
const STATUS =
  'event: status\ndata: {"serverTimeNs":1,"watchedMachines":2,"newestDataNs":null}\n\n';

/** A stream response that sends the given chunks and then ends, or stays open. */
function streamed(chunks: readonly string[], open = false): Response {
  return new Response(
    new ReadableStream({
      start(controller) {
        for (const chunk of chunks) {
          controller.enqueue(encoder.encode(chunk));
        }
        if (!open) {
          controller.close();
        }
      },
    }),
    { headers: { "Content-Type": "text/event-stream" } },
  );
}

/** Follows a stream whose connections answer in turn, until `until` says to stop. */
async function follow(
  answers: (() => Response)[],
  until: (seen: StreamMessage[]) => boolean,
  idleMs = FAST.idleMs,
) {
  const seen: StreamMessage[] = [];
  const bodies: unknown[] = [];
  const stop = new AbortController();
  let call = 0;
  const fetch = ((_url: string, init: RequestInit) => {
    bodies.push(JSON.parse(String(init.body)));
    const answer = answers[Math.min(call, answers.length - 1)];
    call += 1;
    return Promise.resolve(answer?.() ?? new Response(null, { status: 500 }));
  }) as typeof globalThis.fetch;
  await followStream(
    { panes: [] },
    stop.signal,
    (message) => {
      seen.push(message);
      if (until(seen)) {
        stop.abort();
      }
    },
    { ...FAST, idleMs, fetch },
  );
  return { seen, calls: call, bodies };
}

const states = (seen: StreamMessage[]) =>
  seen.flatMap((each) => (each.type === "state" ? [each.state.kind] : []));

describe("live stream", () => {
  test("parses panes off the stream into typed answers", async () => {
    const { seen } = await follow(
      [() => streamed([STATUS, paneEvent("f").slice(0, 40), paneEvent("f").slice(40)], true)],
      (all) => all.some((each) => each.type === "pane"),
    );
    const pane = seen.find((each) => each.type === "pane");
    expect(pane?.type === "pane" && pane.kind === "flame" && pane.value.tree.count).toBe(4);
    expect(states(seen)).toStrictEqual(["connecting", "live"]);
  });

  test("reconnects with growing backoff and starts over once healthy", async () => {
    const { seen } = await follow(
      [
        () => new Response(null, { status: 500 }),
        () => new Response(null, { status: 502 }),
        () => new Response(null, { status: 503 }),
        () => streamed([STATUS]),
        () => new Response(null, { status: 500 }),
      ],
      (all) =>
        all.filter((each) => each.type === "state" && each.state.kind === "reconnecting").length ===
        5,
    );
    const delays = seen.flatMap((each) =>
      each.type === "state" && each.state.kind === "reconnecting" ? [each.state.delayMs] : [],
    );
    // The fourth connection got a status, so the fifth retry waits the shortest time again.
    expect(delays).toStrictEqual([1, 2, 4, 1, 2]);
  });

  test("waits as long as Retry-After asks", async () => {
    const { seen } = await follow(
      [() => new Response(null, { status: 429, headers: { "Retry-After": "7" } })],
      (all) => all.some((each) => each.type === "state" && each.state.kind === "reconnecting"),
    );
    expect(seen.at(-1)).toMatchObject({ state: { kind: "reconnecting", delayMs: 7000 } });
  });

  test("stops for good when the person may not see the scope", async () => {
    for (const answer of [
      () => new Response(null, { status: 401 }),
      () => streamed(['event: status\ndata: {"serverTimeNs":1,"locked":true}\n\n'], true),
    ]) {
      const { seen, calls } = await follow([answer], () => false);
      expect(calls).toBe(1);
      expect(seen.at(-1)).toMatchObject({ type: "state", state: { kind: "closed" } });
    }
  });

  test("a stream that goes quiet is dropped and opened again", async () => {
    const { seen, calls } = await follow(
      [() => streamed([STATUS], true)],
      (all) => all.some((each) => each.type === "state" && each.state.kind === "reconnecting"),
      30,
    );
    expect(calls).toBe(1);
    expect(seen.at(-1)).toMatchObject({ state: { why: "the stream went quiet" } });
  });

  test("a pane services could not answer says why", async () => {
    const failed =
      'event: pane_error\ndata: {"id":"machines","kind":"by_machine","serverTimeNs":1,"message":"internal error"}\n\n';
    const { seen } = await follow([() => streamed([STATUS, failed, paneEvent("f")], true)], (all) =>
      all.some((each) => each.type === "pane"),
    );
    expect(seen.filter((each) => each.type === "pane_error")).toStrictEqual([
      { type: "pane_error", id: "machines", kind: "by_machine", message: "internal error" },
    ]);
  });

  test("a malformed event drops the connection rather than the page", async () => {
    const { seen } = await follow(
      [
        () => streamed(["event: pane\ndata: {nope\n\n"], true),
        () => streamed([STATUS, paneEvent("g")], true),
      ],
      (all) => all.some((each) => each.type === "pane"),
    );
    expect(states(seen)).toStrictEqual(["connecting", "reconnecting", "connecting", "live"]);
  });
});

describe("over time", () => {
  test("the last step reaches the end of its bucket", () => {
    expect(closeSteps([60_000], [3], 60e9)).toStrictEqual({
      xs: new Float64Array([60_000, 120_000]),
      ys: new Float64Array([3, 3]),
    });
    expect(closeSteps([0, 60_000], [1, Number.NaN], 60e9).ys).toStrictEqual(
      new Float64Array([1, Number.NaN, Number.NaN]),
    );
    expect(closeSteps([], [], 60e9).xs).toHaveLength(0);
  });

  test("the machines' shared scale survives a 90-day window and missing buckets", () => {
    // A minute a bucket for 90 days is more arguments than a spread call can take.
    const long = new Float64Array(90 * 24 * 60).fill(1);
    long[77] = 9;
    expect(highest([{ values: long }, { values: [2, Number.NaN, 3] }])).toBe(9);
    expect(highest([{ values: [Number.NaN] }])).toBe(0);
    expect(highest([])).toBe(0);
  });

  test("a strip folds to its width and keeps each cell's peak", () => {
    expect([...poolMax([1, 5, 2, 0, Number.NaN, Number.NaN, 3, 1], 4)]).toStrictEqual([
      5,
      2,
      Number.NaN,
      3,
    ]);
    expect([...poolMax([1, 2], 10)]).toStrictEqual([1, 2]);
    expect(poolMax([], 10)).toHaveLength(1);
    fc.assert(
      fc.property(
        fc.array(fc.oneof(fc.double({ min: 0, max: 1e9 }), fc.constant(Number.NaN)), {
          minLength: 1,
          maxLength: 300,
        }),
        fc.integer({ min: 1, max: 400 }),
        (values, columns) => {
          const cells = poolMax(values, columns);
          expect(cells.length).toBe(Math.min(values.length, columns));
          const finite = values.filter((each) => Number.isFinite(each));
          const top = finite.length > 0 ? Math.max(...finite) : Number.NaN;
          const pooled = [...cells].filter((each) => Number.isFinite(each));
          expect(pooled.length > 0 ? Math.max(...pooled) : Number.NaN).toBe(top);
        },
      ),
    );
  });

  test("the axis spans the chosen window, ending when services answered", () => {
    const answered = 1_800_000_000_000 * 1e6;
    expect(windowOf({ kind: "relative", seconds: 900 }, answered)).toStrictEqual({
      x0: 1_800_000_000_000 - 900_000,
      x1: 1_800_000_000_000,
    });
    expect(windowOf({ kind: "relative", seconds: 3_600 }, answered).x0).toBe(
      1_800_000_000_000 - 3_600_000,
    );
    // Services' shortest window is a minute.
    expect(windowOf({ kind: "relative", seconds: 10 }, answered).x0).toBe(
      1_800_000_000_000 - 60_000,
    );
    expect(windowOf({ kind: "absolute", startMs: 5, endMs: 9 }, null)).toStrictEqual({
      x0: 5,
      x1: 9,
    });
  });

  test("fractions of a core do not round to nothing", () => {
    expect(formatValue(0.001_239_6, "cores")).toBe("0.00124 cores");
    expect(formatValue(2e6, "nanoseconds")).toBe("2 ms");
    expect(formatValue(1, "cores")).toBe("1 core");
    expect(formatValue(0.5, "cores")).toBe("0.5 cores");
    expect(formatValue(12.25, "percent")).toBe("12.3%");
  });
});

describe("fleet client", () => {
  /** A Worker that takes messages and never answers, until it fails. */
  const silent = () => {
    const target = new EventTarget();
    return Object.assign(target, { postMessage: () => {}, terminate: () => {} }) as WorkerLike &
      EventTarget;
  };

  test.each(["error", "messageerror"])(
    "a worker %s ends every query and stream instead of leaving them waiting",
    async (kind) => {
      const worker = silent();
      const client = new FleetClient(worker);
      const asked = client.query("dimensions", {});
      const flushed = client.flush({});
      const seen: StreamMessage[] = [];
      client.stream({}, (message) => seen.push(message));
      worker.dispatchEvent(new Event(kind));
      await expect(asked).rejects.toMatchObject({ status: 0 });
      await expect(flushed).rejects.toMatchObject({ status: 0 });
      expect(seen).toMatchObject([{ type: "state", state: { kind: "closed", status: 0 } }]);
    },
  );

  test("tells the app when services answers a query or the stream 401", () => {
    const worker = silent();
    const client = new FleetClient(worker);
    const heard = vi.fn();
    const stop = onUnauthorized(heard);
    void client.query("dimensions", {}).catch(() => null);
    client.stream({}, () => {});
    const answer = (status: number): FromWorker => ({
      id: 1,
      type: "answer",
      ok: false,
      failure: { status, message: `POST: ${status}`, detail: null, retryAfter: null },
    });
    const closed = (status: number): FromWorker => ({
      id: 2,
      type: "stream",
      message: { type: "state", state: { kind: "closed", status, why: "" } },
    });
    for (const message of [answer(403), closed(403), answer(401), closed(401)]) {
      worker.dispatchEvent(new MessageEvent("message", { data: message }));
    }
    stop();
    expect(heard).toHaveBeenCalledTimes(2);
  });
});

describe("stream status", () => {
  const live = { kind: "live", watchedMachines: 2, newestDataNs: null, serverTimeNs: 1 } as const;
  const hour = { kind: "relative", seconds: 3_600 } as const;

  test("only a relative window that refreshes says Live", () => {
    expect(describeState(live, { range: hour, refresh: "1m" })).toBe("Live · 2 machines");
    expect(following(live, { range: hour, refresh: "1m" })).toBe(true);
    expect(describeState(live, { range: hour, refresh: "off" })).toBe("Not refreshing");
    expect(following(live, { range: hour, refresh: "off" })).toBe(false);
    const fixed = { kind: "absolute", startMs: 1, endMs: 2 } as const;
    expect(describeState(live, { range: fixed, refresh: "1m" })).toBe("Fixed window");
    expect(following(live, { range: fixed, refresh: "1m" })).toBe(false);
  });
});
