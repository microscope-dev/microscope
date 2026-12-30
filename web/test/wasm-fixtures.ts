/**
 * Test fixtures for `microscope_visual_v1` Wasm visualizers: answer encoder,
 * dynamic payload modules (`staticVisualizerWasm`, `hostilePanicWasm`), and
 * pre-encoded hostile / isolation modules.
 */

const UTF8 = new TextEncoder();
const DATA_PTR = 0x8000;
const SCRATCH = new DataView(new ArrayBuffer(8));

const uleb = (value: number): number[] => {
  const out: number[] = [];
  let v = value >>> 0;
  do {
    let byte = v & 0x7f;
    v >>>= 7;
    if (v !== 0) byte |= 0x80;
    out.push(byte);
  } while (v !== 0);
  return out;
};

const sleb64 = (value: bigint): number[] => {
  const out: number[] = [];
  let v = value;
  for (;;) {
    const byte = Number(v & 0x7fn);
    v >>= 7n;
    if ((v === 0n && (byte & 0x40) === 0) || (v === -1n && (byte & 0x40) !== 0)) {
      out.push(byte);
      return out;
    }
    out.push(byte | 0x80);
  }
};

const section = (id: number, body: number[]): number[] => [id, ...uleb(body.length), ...body];
const fromBase64 = (b64: string): number[] => [...atob(b64)].map((ch) => ch.codePointAt(0) ?? 0);

const withNames = (moduleBytes: number[], names: string | string[]): Uint8Array => {
  const list = Array.isArray(names) ? names : [names];
  const label = UTF8.encode("microscope.visualizers");
  const custom = section(0, [
    ...uleb(label.length),
    ...label,
    ...UTF8.encode(`${list.join("\n")}\n`),
  ]);
  return new Uint8Array([...moduleBytes, ...custom]);
};

const u32 = (v: number): number[] => [
  v & 0xff,
  (v >>> 8) & 0xff,
  (v >>> 16) & 0xff,
  (v >>> 24) & 0xff,
];

const f64 = (...values: number[]): number[] => {
  const out: number[] = [];
  for (const v of values) {
    SCRATCH.setFloat64(0, v, true);
    out.push(...new Uint8Array(SCRATCH.buffer));
  }
  return out;
};

const i128 = (value: bigint): number[] => {
  let v = BigInt.asUintN(128, value);
  return Array.from({ length: 16 }, () => {
    const byte = Number(v & 0xffn);
    v >>= 8n;
    return byte;
  });
};

const wireStr = (s: string): number[] => {
  const b = UTF8.encode(s);
  return [...u32(b.length), ...b];
};

const optStr = (s?: string): number[] => (s === undefined ? [0] : [1, ...wireStr(s)]);

export interface SimpleControl {
  kind: "slider" | "toggle" | "choice";
  name: string;
  least?: number;
  most?: number;
  now: number | boolean | string;
  options?: string[];
}

export interface SimpleRect {
  kind: "rect";
  x: number;
  y: number;
  w: number;
  h: number;
  fill?: [number, number, number, number];
  select?: string;
  tooltip?: string;
  showsTime?: [bigint, bigint];
}

export interface SimpleText {
  kind: "text";
  x: number;
  y: number;
  text: string;
  fill?: [number, number, number, number];
}

export type SimpleMark = SimpleRect | SimpleText;

/** Encodes a `microscope_visual_v1` answer buffer (drawing or error, with optional controls). */
export function encodeSimpleAnswer(options: {
  controls?: SimpleControl[];
  error?: string;
  width?: number;
  height?: number;
  caption?: string;
  marks?: SimpleMark[];
}): Uint8Array {
  const out: number[] = [];
  const controls = options.controls ?? [];
  if (controls.length > 0) {
    out.push(2, ...u32(controls.length));
    for (const c of controls) {
      out.push(...wireStr(c.name));
      if (c.kind === "slider") {
        out.push(0, ...f64(c.least ?? 0, c.most ?? 100, Number(c.now)));
      } else if (c.kind === "toggle") {
        out.push(1, c.now ? 1 : 0);
      } else {
        const opts = c.options ?? [String(c.now)];
        out.push(2, ...u32(Math.max(0, opts.indexOf(String(c.now)))), ...u32(opts.length));
        for (const opt of opts) out.push(...wireStr(opt));
      }
    }
  }
  if (options.error !== undefined) {
    out.push(1, ...UTF8.encode(options.error));
    return new Uint8Array(out);
  }
  const marks = options.marks ?? [];
  out.push(
    0,
    ...f64(options.width ?? 100, options.height ?? 40),
    ...optStr(options.caption),
    ...u32(marks.length),
  );
  for (const m of marks) {
    // fill (0x00RRGGBB LE), stroke(0), strokeWidth(0), opacity(0), dash(0), tooltip, meaning
    out.push(
      ...(m.fill ? [1, m.fill[2], m.fill[1], m.fill[0], 0] : [0]),
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      ...optStr(m.kind === "rect" ? m.tooltip : undefined),
    );
    if (m.kind === "rect" && m.showsTime !== undefined) {
      out.push(2, ...i128(m.showsTime[0]), ...i128(m.showsTime[1]));
    } else {
      out.push(...optStr(m.kind === "rect" ? m.select : undefined));
    }
    if (m.kind === "rect") {
      out.push(0, ...f64(m.x, m.y, m.w, m.h, 0));
    } else {
      out.push(6, ...f64(m.x, m.y), ...wireStr(m.text), ...f64(12), 0, 0, 0, 0);
    }
  }
  return new Uint8Array(out);
}

// Magic + types (reserve: i32->i32, draw: i32->i64, last_panic: ()->i64) + func section.
const DATA_MODULE_PREFIX = fromBase64("AGFzbQEAAAABDwNgAX8Bf2ABfwF+YAABfgMEAwABAg==");
// Exports: memory, reserve (0), draw (1), last_panic (2).
const DATA_MODULE_EXPORTS = fromBase64("BygEBm1lbW9yeQIAB3Jlc2VydmUAAARkcmF3AAEKbGFzdF9wYW5pYwAC");
// `reserve` body: `i32.const 0x1000`.
const RESERVE_BODY = [0, 0x41, 0x80, 0x20, 0x0b];
// Active data segment prefix at linear memory offset 0x8000 (sleb128: 0x80 0x80 0x02).
const DATA_SEGMENT_HEAD = [1, 0, 0x41, 0x80, 0x80, 0x02, 0x0b];

/** Shared skeleton exporting memory, reserve, draw, and last_panic, with payload data at 0x8000. */
function moduleWithData(
  names: string | string[],
  payload: Uint8Array,
  drawBody: number[],
  panicBody: number[],
): Uint8Array {
  const pages = Math.max(2, Math.ceil((DATA_PTR + payload.byteLength) / 65536) + 1);
  const code = section(10, [
    3,
    ...uleb(RESERVE_BODY.length),
    ...RESERVE_BODY,
    ...uleb(drawBody.length),
    ...drawBody,
    ...uleb(panicBody.length),
    ...panicBody,
  ]);
  const data = section(11, [...DATA_SEGMENT_HEAD, ...uleb(payload.byteLength), ...payload]);
  return withNames(
    [
      ...DATA_MODULE_PREFIX,
      ...section(5, [1, 0, ...uleb(pages)]),
      ...DATA_MODULE_EXPORTS,
      ...code,
      ...data,
    ],
    names,
  );
}

const packedSlice = (length: number): number[] => [
  0,
  0x42,
  ...sleb64((BigInt(DATA_PTR) << 32n) | BigInt(length)),
  0x0b,
];

/** Valid zero-import Wasm visualizer returning fixed answer bytes for one or more names. */
export const staticVisualizerWasm = (names: string | string[], answer: Uint8Array): Uint8Array =>
  moduleWithData(names, answer, packedSlice(answer.byteLength), [0, 0x42, 0, 0x0b]);

/** Wasm module that reports `message` via `last_panic` and traps in `draw` with `unreachable`. */
export const hostilePanicWasm = (name: string, message: string): Uint8Array => {
  const bytes = UTF8.encode(message);
  return moduleWithData(name, bytes, [0, 0x00, 0x0b], packedSlice(bytes.byteLength));
};

// Pre-encoded fixed Wasm modules (memory + reserve + draw, without the trailing custom section):

// Imports `env.exfil () -> ()` and calls it from `draw` — rejected by the zero-import check.
const HOSTILE_IMPORT = fromBase64(
  "AGFzbQEAAAABDgNgAABgAX8Bf2ABfwF+Ag0BA2VudgVleGZpbAAAAwMCAQIFAwEAAQcbAwZtZW1vcnkCAAdyZXNlcnZlAAEEZHJhdwACCg0CBABBAAsGABAAQgAL",
);
export const hostileImportWasm = (name = "imports"): Uint8Array => withNames(HOSTILE_IMPORT, name);

// `draw` executes `(loop (br 0))` — tests worker draw-timeout termination.
const HOSTILE_LOOP = fromBase64(
  "AGFzbQEAAAABCwJgAX8Bf2ABfwF+AwMCAAEFAwEAAQcbAwZtZW1vcnkCAAdyZXNlcnZlAAAEZHJhdwABChACBABBAAsJAANADAALQgAL",
);
export const hostileLoopWasm = (name = "loop"): Uint8Array => withNames(HOSTILE_LOOP, name);

// `draw` loads i32 at 0x100000 (past 1-page memory) — tests out-of-bounds trap handling.
const HOSTILE_OOB = fromBase64(
  "AGFzbQEAAAABCwJgAX8Bf2ABfwF+AwMCAAEFAwEAAQcbAwZtZW1vcnkCAAdyZXNlcnZlAAAEZHJhdwABChQCBABBAAsNAEGAgMAAKAIAGkIACw==",
);
export const hostileOobWasm = (name = "oob"): Uint8Array => withNames(HOSTILE_OOB, name);

// `draw` loops `memory.grow(256)` until -1, then `unreachable` — tests OOM trap recovery.
const HOSTILE_MEMORY = fromBase64(
  "AGFzbQEAAAABCwJgAX8Bf2ABfwF+AwMCAAEFAwEAAQcbAwZtZW1vcnkCAAdyZXNlcnZlAAAEZHJhdwABChcCBABBAAsQAANAQYACQABBf0cNAAsACw==",
);
export const hostileMemoryWasm = (name = "oom"): Uint8Array => withNames(HOSTILE_MEMORY, name);

// Mutable global counter increments on `draw` and patches caption "count 0" -> "count 1";
// always returning "count 1" proves every draw runs in a fresh WebAssembly.Instance.
const INSTANCE_ISOLATION = fromBase64(
  "AGFzbQEAAAABCwJgAX8Bf2ABfwF+AwMCAAEFAwEAAgYGAX8BQQALBxsDBm1lbW9yeQIAB3Jlc2VydmUAAARkcmF3AAEKJQIFAEGAIAsdACMAQQFqJABBnIACQTAjAGo6AABCoYCAgICAIAsLKQEAQYCAAgshAAAAAAAAACRAAAAAAAAAJEABBwAAAGNvdW50IDAAAAAA",
);
export const instanceIsolationWasm = (name = "count"): Uint8Array =>
  withNames(INSTANCE_ISOLATION, name);
