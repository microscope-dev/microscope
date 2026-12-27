/**
 * Pure-TypeScript WebAssembly binary builder for unit, browser, and E2E tests.
 * Builds zero-import `microscope_visual_v1` guest modules (including hostile
 * modules for import rejection, OOB trap, memory exhaustion, infinite loop,
 * panic messages, controls, and instance isolation).
 */

const UTF8 = new TextEncoder();

function uleb(value: number): number[] {
  const out: number[] = [];
  let v = value >>> 0;
  do {
    let byte = v & 0x7f;
    v >>>= 7;
    if (v !== 0) byte |= 0x80;
    out.push(byte);
  } while (v !== 0);
  return out;
}

function sleb(value: number): number[] {
  const out: number[] = [];
  let v = Math.trunc(value);
  for (;;) {
    const byte = v & 0x7f;
    v >>= 7;
    if ((v === 0 && (byte & 0x40) === 0) || (v === -1 && (byte & 0x40) !== 0)) {
      out.push(byte);
      return out;
    }
    out.push(byte | 0x80);
  }
}

function sleb64(value: bigint): number[] {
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
}

function section(id: number, body: number[]): number[] {
  return [id, ...uleb(body.length), ...body];
}

function strBytes(s: string): number[] {
  const b = [...UTF8.encode(s)];
  return [...uleb(b.length), ...b];
}

function customSection(name: string, payload: Uint8Array | number[]): number[] {
  return section(0, [...strBytes(name), ...payload]);
}

function f64Bytes(value: number): number[] {
  const buf = new ArrayBuffer(8);
  new DataView(buf).setFloat64(0, value, true);
  return [...new Uint8Array(buf)];
}

function u32Bytes(value: number): number[] {
  const buf = new ArrayBuffer(4);
  new DataView(buf).setUint32(0, value >>> 0, true);
  return [...new Uint8Array(buf)];
}

function i128Bytes(value: bigint): number[] {
  let v = BigInt.asUintN(128, value);
  const out: number[] = [];
  for (let i = 0; i < 16; i++) {
    out.push(Number(v & 0xffn));
    v >>= 8n;
  }
  return out;
}

function wireStr(out: number[], s: string): void {
  const b = UTF8.encode(s);
  out.push(...u32Bytes(b.length), ...b);
}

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
    out.push(2, ...u32Bytes(controls.length));
    for (const c of controls) {
      wireStr(out, c.name);
      if (c.kind === "slider") {
        out.push(
          0,
          ...f64Bytes(c.least ?? 0),
          ...f64Bytes(c.most ?? 100),
          ...f64Bytes(Number(c.now)),
        );
      } else if (c.kind === "toggle") {
        out.push(1, c.now ? 1 : 0);
      } else {
        const opts = c.options ?? [String(c.now)];
        out.push(
          2,
          ...u32Bytes(Math.max(0, opts.indexOf(String(c.now)))),
          ...u32Bytes(opts.length),
        );
        for (const opt of opts) wireStr(out, opt);
      }
    }
  }
  if (options.error !== undefined) {
    out.push(1, ...UTF8.encode(options.error));
    return new Uint8Array(out);
  }
  out.push(0, ...f64Bytes(options.width ?? 100), ...f64Bytes(options.height ?? 40));
  if (options.caption === undefined) {
    out.push(0);
  } else {
    out.push(1);
    wireStr(out, options.caption);
  }
  const marks = options.marks ?? [];
  out.push(...u32Bytes(marks.length));
  for (const m of marks) {
    // fill, stroke, strokeWidth, opacity, dash(0), tooltip, meaning
    if (m.fill) {
      // Colors are u32 little-endian 0x00RRGGBB.
      out.push(1, m.fill[2], m.fill[1], m.fill[0], 0);
    } else {
      out.push(0);
    }
    out.push(0, 0, 0, ...u32Bytes(0));
    if (m.kind === "rect" && m.tooltip !== undefined) {
      out.push(1);
      wireStr(out, m.tooltip);
    } else {
      out.push(0);
    }
    if (m.kind === "rect" && m.showsTime !== undefined) {
      out.push(2, ...i128Bytes(m.showsTime[0]), ...i128Bytes(m.showsTime[1]));
    } else if (m.kind === "rect" && m.select !== undefined) {
      out.push(1);
      wireStr(out, m.select);
    } else {
      out.push(0);
    }
    if (m.kind === "rect") {
      out.push(
        0,
        ...f64Bytes(m.x),
        ...f64Bytes(m.y),
        ...f64Bytes(m.w),
        ...f64Bytes(m.h),
        ...f64Bytes(0),
      );
    } else {
      out.push(6, ...f64Bytes(m.x), ...f64Bytes(m.y));
      wireStr(out, m.text);
      out.push(...f64Bytes(12), 0, 0, 0, 0);
    }
  }
  return new Uint8Array(out);
}

/**
 * Builds a valid zero-import Wasm visualizer module returning fixed answer bytes.
 * Supports exporting one or multiple visualizer names in `microscope.visualizers`.
 */
export function staticVisualizerWasm(names: string | string[], answer: Uint8Array): Uint8Array {
  const list = Array.isArray(names) ? names : [names];
  const answerPtr = 0x8000;
  const packed = (BigInt(answerPtr) << 32n) | BigInt(answer.byteLength);
  // Types: 0=(i32)->(i32), 1=(i32)->(i64), 2=()->(i64)
  const types = section(1, [3, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e, 0x60, 0, 1, 0x7e]);
  const funcs = section(3, [3, 0, 1, 2]);
  const pages = Math.max(2, Math.ceil((answerPtr + answer.byteLength) / 65536) + 1);
  const mem = section(5, [1, 0, ...uleb(pages)]);
  const exports = section(7, [
    4,
    ...strBytes("memory"),
    2,
    0,
    ...strBytes("reserve"),
    0,
    0,
    ...strBytes("draw"),
    0,
    1,
    ...strBytes("last_panic"),
    0,
    2,
  ]);
  const bodyReserve = [0, 0x41, ...sleb(0x1000), 0x0b];
  const bodyDraw = [0, 0x42, ...sleb64(packed), 0x0b];
  const bodyPanic = [0, 0x42, 0, 0x0b];
  const code = section(10, [
    3,
    ...uleb(bodyReserve.length),
    ...bodyReserve,
    ...uleb(bodyDraw.length),
    ...bodyDraw,
    ...uleb(bodyPanic.length),
    ...bodyPanic,
  ]);
  const data = section(11, [
    1,
    0,
    0x41,
    ...sleb(answerPtr),
    0x0b,
    ...uleb(answer.byteLength),
    ...answer,
  ]);
  const custom = customSection("microscope.visualizers", UTF8.encode(`${list.join("\n")}\n`));
  return new Uint8Array([
    0x00,
    0x61,
    0x73,
    0x6d,
    0x01,
    0x00,
    0x00,
    0x00,
    ...types,
    ...funcs,
    ...mem,
    ...exports,
    ...code,
    ...data,
    ...custom,
  ]);
}

/** Hostile Wasm module that tries to import a host function `env.exfil`. */
export function hostileImportWasm(name = "imports"): Uint8Array {
  const types = section(1, [3, 0x60, 0, 0, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e]);
  const imports = section(2, [1, ...strBytes("env"), ...strBytes("exfil"), 0, 0]);
  const funcs = section(3, [2, 1, 2]);
  const mem = section(5, [1, 0, 1]);
  const exports = section(7, [
    3,
    ...strBytes("memory"),
    2,
    0,
    ...strBytes("reserve"),
    0,
    1,
    ...strBytes("draw"),
    0,
    2,
  ]);
  const bodyReserve = [0, 0x41, 0, 0x0b];
  const bodyDraw = [0, 0x10, 0, 0x42, 0, 0x0b];
  const code = section(10, [
    2,
    ...uleb(bodyReserve.length),
    ...bodyReserve,
    ...uleb(bodyDraw.length),
    ...bodyDraw,
  ]);
  const custom = customSection("microscope.visualizers", UTF8.encode(`${name}\n`));
  return new Uint8Array([
    0x00,
    0x61,
    0x73,
    0x6d,
    0x01,
    0x00,
    0x00,
    0x00,
    ...types,
    ...imports,
    ...funcs,
    ...mem,
    ...exports,
    ...code,
    ...custom,
  ]);
}

/** Hostile Wasm module whose `draw` runs an infinite loop. */
export function hostileLoopWasm(name = "loop"): Uint8Array {
  const types = section(1, [2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e]);
  const funcs = section(3, [2, 0, 1]);
  const mem = section(5, [1, 0, 1]);
  const exports = section(7, [
    3,
    ...strBytes("memory"),
    2,
    0,
    ...strBytes("reserve"),
    0,
    0,
    ...strBytes("draw"),
    0,
    1,
  ]);
  const bodyReserve = [0, 0x41, 0, 0x0b];
  // (loop (br 0)) i64.const 0
  const bodyDraw = [0, 0x03, 0x40, 0x0c, 0, 0x0b, 0x42, 0, 0x0b];
  const code = section(10, [
    2,
    ...uleb(bodyReserve.length),
    ...bodyReserve,
    ...uleb(bodyDraw.length),
    ...bodyDraw,
  ]);
  const custom = customSection("microscope.visualizers", UTF8.encode(`${name}\n`));
  return new Uint8Array([
    0x00,
    0x61,
    0x73,
    0x6d,
    0x01,
    0x00,
    0x00,
    0x00,
    ...types,
    ...funcs,
    ...mem,
    ...exports,
    ...code,
    ...custom,
  ]);
}

/** Hostile Wasm module whose `draw` reads wildly out of bounds. */
export function hostileOobWasm(name = "oob"): Uint8Array {
  const types = section(1, [2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e]);
  const funcs = section(3, [2, 0, 1]);
  const mem = section(5, [1, 0, 1]);
  const exports = section(7, [
    3,
    ...strBytes("memory"),
    2,
    0,
    ...strBytes("reserve"),
    0,
    0,
    ...strBytes("draw"),
    0,
    1,
  ]);
  const bodyReserve = [0, 0x41, 0, 0x0b];
  // i32.const 0x100000; i32.load; drop; i64.const 0
  const bodyDraw = [0, 0x41, ...sleb(0x100000), 0x28, 2, 0, 0x1a, 0x42, 0, 0x0b];
  const code = section(10, [
    2,
    ...uleb(bodyReserve.length),
    ...bodyReserve,
    ...uleb(bodyDraw.length),
    ...bodyDraw,
  ]);
  const custom = customSection("microscope.visualizers", UTF8.encode(`${name}\n`));
  return new Uint8Array([
    0x00,
    0x61,
    0x73,
    0x6d,
    0x01,
    0x00,
    0x00,
    0x00,
    ...types,
    ...funcs,
    ...mem,
    ...exports,
    ...code,
    ...custom,
  ]);
}

/** Hostile Wasm module that tries to grow memory until OOM, then traps. */
export function hostileMemoryWasm(name = "oom"): Uint8Array {
  const types = section(1, [2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e]);
  const funcs = section(3, [2, 0, 1]);
  // No max limit: tries to grow 256 pages at a time until memory.grow returns -1, then traps.
  const mem = section(5, [1, 0, 1]);
  const exports = section(7, [
    3,
    ...strBytes("memory"),
    2,
    0,
    ...strBytes("reserve"),
    0,
    0,
    ...strBytes("draw"),
    0,
    1,
  ]);
  const bodyReserve = [0, 0x41, 0, 0x0b];
  // loop: memory.grow(256) != -1 -> br 0; end; unreachable
  const bodyDraw = [
    0,
    0x03,
    0x40,
    0x41,
    ...sleb(256),
    0x40,
    0x00,
    0x41,
    ...sleb(-1),
    0x47,
    0x0d,
    0,
    0x0b,
    0x00,
    0x0b,
  ];
  const code = section(10, [
    2,
    ...uleb(bodyReserve.length),
    ...bodyReserve,
    ...uleb(bodyDraw.length),
    ...bodyDraw,
  ]);
  const custom = customSection("microscope.visualizers", UTF8.encode(`${name}\n`));
  return new Uint8Array([
    0x00,
    0x61,
    0x73,
    0x6d,
    0x01,
    0x00,
    0x00,
    0x00,
    ...types,
    ...funcs,
    ...mem,
    ...exports,
    ...code,
    ...custom,
  ]);
}

/** Wasm module that records a panic message via `last_panic` and traps with `unreachable`. */
export function hostilePanicWasm(name: string, message: string): Uint8Array {
  const msgBytes = UTF8.encode(message);
  const msgPtr = 0x8000;
  const packed = (BigInt(msgPtr) << 32n) | BigInt(msgBytes.byteLength);
  const types = section(1, [3, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e, 0x60, 0, 1, 0x7e]);
  const funcs = section(3, [3, 0, 1, 2]);
  const mem = section(5, [1, 0, 2]);
  const exports = section(7, [
    4,
    ...strBytes("memory"),
    2,
    0,
    ...strBytes("reserve"),
    0,
    0,
    ...strBytes("draw"),
    0,
    1,
    ...strBytes("last_panic"),
    0,
    2,
  ]);
  const bodyReserve = [0, 0x41, ...sleb(0x1000), 0x0b];
  const bodyDraw = [0, 0x00, 0x0b];
  const bodyPanic = [0, 0x42, ...sleb64(packed), 0x0b];
  const code = section(10, [
    3,
    ...uleb(bodyReserve.length),
    ...bodyReserve,
    ...uleb(bodyDraw.length),
    ...bodyDraw,
    ...uleb(bodyPanic.length),
    ...bodyPanic,
  ]);
  const data = section(11, [
    1,
    0,
    0x41,
    ...sleb(msgPtr),
    0x0b,
    ...uleb(msgBytes.byteLength),
    ...msgBytes,
  ]);
  const custom = customSection("microscope.visualizers", UTF8.encode(`${name}\n`));
  return new Uint8Array([
    0x00,
    0x61,
    0x73,
    0x6d,
    0x01,
    0x00,
    0x00,
    0x00,
    ...types,
    ...funcs,
    ...mem,
    ...exports,
    ...code,
    ...data,
    ...custom,
  ]);
}

/**
 * Wasm module with a mutable counter global that increments on every `draw` and
 * patches the single ASCII digit of the caption (`count 1`, `count 2`, ...).
 * Proves each draw runs in a fresh `WebAssembly.Instance` (always returns `count 1`).
 */
export function instanceIsolationWasm(name = "count"): Uint8Array {
  const answer = encodeSimpleAnswer({ width: 10, height: 10, caption: "count 0" });
  const answerPtr = 0x8000;
  const digitOffset = answerPtr + answer.byteLength - 1;
  // Find exact offset of '0' (0x30) in caption inside answer
  const digitIdx = answer.lastIndexOf(0x30);
  const patchAddr = answerPtr + (digitIdx >= 0 ? digitIdx : answer.byteLength - 1);
  const packed = (BigInt(answerPtr) << 32n) | BigInt(answer.byteLength);

  const types = section(1, [2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e]);
  const funcs = section(3, [2, 0, 1]);
  const mem = section(5, [1, 0, 2]);
  // One mutable i32 global initialized to 0
  const globals = section(6, [1, 0x7f, 1, 0x41, 0, 0x0b]);
  const exports = section(7, [
    3,
    ...strBytes("memory"),
    2,
    0,
    ...strBytes("reserve"),
    0,
    0,
    ...strBytes("draw"),
    0,
    1,
  ]);
  const bodyReserve = [0, 0x41, ...sleb(0x1000), 0x0b];
  // global.set 0 (global.get 0 + 1); i32.store8[patchAddr] = 0x30 + global.get 0; return packed
  const bodyDraw = [
    0,
    0x23,
    0,
    0x41,
    1,
    0x6a,
    0x24,
    0,
    0x41,
    ...sleb(patchAddr),
    0x41,
    0x30,
    0x23,
    0,
    0x6a,
    0x3a,
    0,
    0,
    0x42,
    ...sleb64(packed),
    0x0b,
  ];
  const code = section(10, [
    2,
    ...uleb(bodyReserve.length),
    ...bodyReserve,
    ...uleb(bodyDraw.length),
    ...bodyDraw,
  ]);
  const data = section(11, [
    1,
    0,
    0x41,
    ...sleb(answerPtr),
    0x0b,
    ...uleb(answer.byteLength),
    ...answer,
  ]);
  const custom = customSection("microscope.visualizers", UTF8.encode(`${name}\n`));
  void digitOffset;
  return new Uint8Array([
    0x00,
    0x61,
    0x73,
    0x6d,
    0x01,
    0x00,
    0x00,
    0x00,
    ...types,
    ...funcs,
    ...mem,
    ...globals,
    ...exports,
    ...code,
    ...data,
    ...custom,
  ]);
}
