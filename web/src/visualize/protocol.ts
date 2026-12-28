//! Host-side implementation of `microscope_visual_v1` in TypeScript.
//!
//! Mirrors `crates/microscope-visual`: encodes inputs (including columnar tables,
//! enums, and maps), reads the `microscope.visualizers` custom section, and
//! strictly decodes and validates untrusted guest answers into `Visualization`s
//! and host-managed `Control`s.

import {
  isPathData,
  MOST_PIXELS,
  MOST_SHAPES,
  MOST_TEXT,
  type Band,
  type Shape,
  type Visualization,
  VisualizationError,
} from "./visualization";

export { isVisualizerName, SECTION_NAME, visualizerNames } from "./section";

export const MAX_MODULE_BYTES = 4 * 1024 * 1024;
const MAX_SIDE = 32_768;
const MAX_DEPTH = 32;
const MAX_POINTS = 4_000_000;
const MAX_PATH = 4 * 1024 * 1024;
const MAX_CHARACTERS = 8 * 1024 * 1024;
const MAX_CONTROLS = 32;
const MAX_CHOICES = 32;
const MAX_CONTROL_NAME = 128;
const MAX_SELECT_PATH = 1_024;

const TABLE_TAG = Symbol("visualTable");
const ENUM_TAG = Symbol("visualEnum");
const MAP_TAG = Symbol("visualMap");
const RAW_TAG = Symbol("visualRaw");

export type VisualTypedArray =
  | Int8Array
  | Uint8Array
  | Uint8ClampedArray
  | Int16Array
  | Uint16Array
  | Int32Array
  | Uint32Array
  | BigInt64Array
  | BigUint64Array
  | Float32Array
  | Float64Array;

export type VisualValue =
  | null
  | boolean
  | number
  | bigint
  | string
  | VisualValue[]
  | VisualTypedArray
  | { [member: string]: VisualValue };

/** Pre-encoded `microscope_visual_v1` value bytes spliced verbatim by `encodeValue`. */
export interface RawVisualValue {
  readonly [RAW_TAG]: true;
  readonly bytes: Uint8Array;
}

export function rawVisualValue(bytes: Uint8Array): RawVisualValue {
  return { [RAW_TAG]: true, bytes };
}

export type Control =
  | { kind: "slider"; name: string; least: number; most: number; now: number }
  | { kind: "toggle"; name: string; now: boolean }
  | { kind: "choice"; name: string; options: string[]; now: string };

export type VisualAnswer =
  | { kind: "drawing"; controls: Control[]; visualization: Visualization }
  | { kind: "error"; controls: Control[]; message: string };

/** Explicit marker for a columnar table passed to `encodeValue`. */
export interface ColumnarTable {
  readonly [TABLE_TAG]: true;
  readonly rowCount: number;
  readonly columns: readonly ColumnarColumn[];
}

export type ColumnarColumn =
  | { name: string; kind: "nulls" }
  | { name: string; kind: "f64"; values: Float64Array; valid?: readonly boolean[] }
  | { name: string; kind: "i128"; values: readonly bigint[]; valid?: readonly boolean[] }
  | { name: string; kind: "bool"; values: readonly boolean[]; valid?: readonly boolean[] }
  | { name: string; kind: "str"; values: readonly string[]; valid?: readonly boolean[] }
  | { name: string; kind: "any"; values: readonly unknown[] };

/** Explicit marker for a first-class enum passed to `encodeValue`. */
export interface VisualEnum {
  readonly [ENUM_TAG]: true;
  readonly name: string | null;
  readonly value: unknown;
}

/** Explicit marker for a first-class map passed to `encodeValue`. */
export interface VisualMap {
  readonly [MAP_TAG]: true;
  readonly entries: readonly (readonly [unknown, unknown])[];
}

export function columnarTable(rowCount: number, columns: readonly ColumnarColumn[]): ColumnarTable {
  return { [TABLE_TAG]: true, rowCount, columns };
}

export function visualEnum(name: string | null, value: unknown): VisualEnum {
  return { [ENUM_TAG]: true, name, value };
}

export function visualMap(entries: readonly (readonly [unknown, unknown])[]): VisualMap {
  return { [MAP_TAG]: true, entries };
}

const KINDS = [
  Uint8Array,
  Uint8ClampedArray,
  Int8Array,
  Uint16Array,
  Int16Array,
  Uint32Array,
  Int32Array,
  BigUint64Array,
  BigInt64Array,
  Float32Array,
  Float64Array,
] as const;

const MOST_I128 = (1n << 127n) - 1n;
const UTF8_ENCODE = new TextEncoder();
const UTF8_DECODE = new TextDecoder("utf-8", { fatal: true });

export function isSelectPath(value: string): boolean {
  return (
    value.length > 0 &&
    value.length <= MAX_SELECT_PATH &&
    /^(?:[A-Za-z_][A-Za-z0-9_]*|\[\d+\])(?:\.[A-Za-z_][A-Za-z0-9_]*|\[\d+\])*$/u.test(value)
  );
}

/** Encodes a host message into `microscope_visual_v1` binary input bytes. */
export function encodeValue(value: unknown): Uint8Array {
  let bytes = new Uint8Array(1024);
  let view = new DataView(bytes.buffer);
  let at = 0;

  const room = (n: number) => {
    if (at + n <= bytes.length) return;
    const grown = new Uint8Array(Math.max(bytes.length * 2, at + n));
    grown.set(bytes);
    bytes = grown;
    view = new DataView(bytes.buffer);
  };
  const byte = (b: number) => {
    room(1);
    bytes[at++] = b;
  };
  const u32 = (n: number) => {
    room(4);
    view.setUint32(at, n >>> 0, true);
    at += 4;
  };
  const f64 = (v: number) => {
    room(8);
    view.setFloat64(at, v, true);
    at += 8;
  };
  const i128 = (v: bigint) => {
    room(16);
    view.setBigUint64(at, BigInt.asUintN(64, v), true);
    view.setBigUint64(at + 8, BigInt.asUintN(64, v >> 64n), true);
    at += 16;
  };
  const str = (s: string) => {
    room(4 + s.length * 3);
    const { written } = UTF8_ENCODE.encodeInto(s, bytes.subarray(at + 4));
    view.setUint32(at, written, true);
    at += 4 + written;
  };
  const bitmap = (bits: readonly boolean[]) => {
    const byteLen = Math.ceil(bits.length / 8);
    room(byteLen);
    bytes.fill(0, at, at + byteLen);
    for (let i = 0; i < bits.length; i++) {
      if (bits[i]) {
        const idx = at + (i >> 3);
        bytes[idx] = (bytes[idx] ?? 0) | (1 << (i & 7));
      }
    }
    at += byteLen;
  };
  const validity = (valid: readonly boolean[] | undefined) => {
    if (valid) {
      byte(1);
      bitmap(valid);
    } else {
      byte(0);
    }
  };

  const writeTable = (table: ColumnarTable) => {
    byte(10);
    u32(table.rowCount);
    u32(table.columns.length);
    for (const col of table.columns) {
      str(col.name);
      switch (col.kind) {
        case "nulls":
          byte(0);
          break;
        case "f64":
          byte(1);
          validity(col.valid);
          for (let i = 0; i < col.values.length; i++) f64(col.values[i] ?? 0);
          break;
        case "i128":
          byte(2);
          validity(col.valid);
          for (const v of col.values) i128(v);
          break;
        case "bool":
          byte(3);
          validity(col.valid);
          bitmap(col.values);
          break;
        case "str": {
          byte(4);
          validity(col.valid);
          const encoded = col.values.map((s) => UTF8_ENCODE.encode(s));
          let offset = 0;
          u32(0);
          for (const chunk of encoded) {
            offset += chunk.length;
            u32(offset);
          }
          room(offset);
          for (const chunk of encoded) {
            bytes.set(chunk, at);
            at += chunk.length;
          }
          break;
        }
        case "any":
          byte(5);
          for (const item of col.values) write(item);
          break;
      }
    }
  };

  const write = (v: unknown) => {
    if (v === null || v === undefined) {
      byte(0);
    } else if (typeof v === "boolean") {
      byte(v ? 2 : 1);
    } else if (typeof v === "number") {
      byte(3);
      f64(v);
    } else if (typeof v === "bigint") {
      byte(v > MOST_I128 ? 5 : 4);
      i128(v);
    } else if (typeof v === "string") {
      byte(6);
      str(v);
    } else if (Array.isArray(v)) {
      byte(7);
      u32(v.length);
      for (const item of v) write(item);
    } else if (ArrayBuffer.isView(v)) {
      const kindIdx = KINDS.findIndex((ctor) => v instanceof ctor);
      if (kindIdx < 0) throw new TypeError("unsupported typed array");
      byte(9);
      byte(kindIdx);
      u32(v.byteLength);
      room(v.byteLength);
      bytes.set(new Uint8Array(v.buffer, v.byteOffset, v.byteLength), at);
      at += v.byteLength;
    } else if (typeof v === "object") {
      if (RAW_TAG in v) {
        const raw = (v as RawVisualValue).bytes;
        room(raw.byteLength);
        bytes.set(raw, at);
        at += raw.byteLength;
        return;
      }
      if (TABLE_TAG in v) {
        writeTable(v as ColumnarTable);
        return;
      }
      if (ENUM_TAG in v) {
        const e = v as VisualEnum;
        byte(11);
        if (e.name === null) {
          byte(0);
        } else {
          byte(1);
          str(e.name);
        }
        write(e.value);
        return;
      }
      if (MAP_TAG in v) {
        const m = v as VisualMap;
        byte(12);
        u32(m.entries.length);
        for (const [k, val] of m.entries) {
          write(k);
          write(val);
        }
        return;
      }
      const members = Object.entries(v as Record<string, unknown>).filter(
        ([, member]) => member !== undefined,
      );
      byte(8);
      u32(members.length);
      for (const [name, member] of members) {
        str(name);
        write(member);
      }
    } else {
      byte(0);
    }
  };

  write(value);
  return bytes.slice(0, at);
}

const MAX_VALUE_DEPTH = 64;

/** Decodes a `microscope_visual_v1` binary value (symmetric with `encodeValue`). */
export function decodeValue(bytes: Uint8Array): VisualValue {
  const r = new Reader(bytes);

  const readStr = (): string => {
    const len = r.u32();
    try {
      return UTF8_DECODE.decode(r.take(len));
    } catch {
      throw new VisualizationError("value string is not valid UTF-8");
    }
  };

  const read = (depth: number): VisualValue => {
    if (depth > MAX_VALUE_DEPTH) {
      throw new VisualizationError(`values nest more than ${MAX_VALUE_DEPTH} deep`);
    }
    const tag = r.byte();
    switch (tag) {
      case 0:
        return null;
      case 1:
        return false;
      case 2:
        return true;
      case 3:
        return r.f64();
      case 4:
        return r.i128();
      case 5: {
        if (r.remaining < 16) {
          throw new VisualizationError("the answer ends early");
        }
        const lo = r.view.getBigUint64(r.at, true);
        const hi = r.view.getBigUint64(r.at + 8, true);
        r.at += 16;
        return (hi << 64n) | lo;
      }
      case 6:
        return readStr();
      case 7: {
        const count = r.u32();
        const items: VisualValue[] = [];
        for (let i = 0; i < count; i++) {
          items.push(read(depth + 1));
        }
        return items;
      }
      case 8: {
        const count = r.u32();
        const record: { [member: string]: VisualValue } = {};
        for (let i = 0; i < count; i++) {
          const name = readStr();
          // A member named __proto__ must be a data property, not the prototype.
          Object.defineProperty(record, name, {
            value: read(depth + 1),
            enumerable: true,
            writable: true,
            configurable: true,
          });
        }
        return record;
      }
      case 9: {
        const kindIdx = r.byte();
        const Kind = KINDS[kindIdx];
        if (Kind === undefined) {
          throw new VisualizationError(`unknown array kind ${kindIdx}`);
        }
        const byteLen = r.u32();
        if (byteLen % Kind.BYTES_PER_ELEMENT !== 0) {
          throw new VisualizationError(
            `array byte length ${byteLen} is not a multiple of ${Kind.BYTES_PER_ELEMENT}`,
          );
        }
        const slice = r.take(byteLen);
        // Copy into a dedicated aligned buffer so it neither misaligns nor retains the frame.
        const copy = slice.slice();
        return new Kind(copy.buffer);
      }
      case 11: {
        const hasName = r.flag("enum name flag");
        const name = hasName ? readStr() : null;
        return { name, value: read(depth + 1) };
      }
      case 12: {
        const count = r.u32();
        const entries: VisualValue[] = [];
        for (let i = 0; i < count; i++) {
          entries.push([read(depth + 1), read(depth + 1)]);
        }
        return entries;
      }
      default:
        throw new VisualizationError(`unknown value tag ${tag}`);
    }
  };

  const value = read(0);
  if (r.remaining !== 0) {
    throw new VisualizationError(`${r.remaining} trailing byte(s) after value`);
  }
  return value;
}

class Reader {
  readonly bytes: Uint8Array;
  readonly view: DataView;
  at = 0;

  constructor(bytes: Uint8Array) {
    this.bytes = bytes;
    this.view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  }

  get remaining(): number {
    return this.bytes.length - this.at;
  }

  take(n: number): Uint8Array {
    if (n < 0 || n > this.bytes.length - this.at) {
      throw new VisualizationError("the answer ends early");
    }
    const slice = this.bytes.subarray(this.at, this.at + n);
    this.at += n;
    return slice;
  }

  byte(): number {
    const b = this.take(1)[0];
    if (b === undefined) throw new VisualizationError("the answer ends early");
    return b;
  }

  flag(what: string): boolean {
    const b = this.byte();
    if (b === 0) return false;
    if (b === 1) return true;
    throw new VisualizationError(`${what} must be 0 or 1, not ${b}`);
  }

  u32(): number {
    if (this.bytes.length - this.at < 4) {
      throw new VisualizationError("the answer ends early");
    }
    const v = this.view.getUint32(this.at, true);
    this.at += 4;
    return v;
  }

  f64(): number {
    if (this.bytes.length - this.at < 8) {
      throw new VisualizationError("the answer ends early");
    }
    const v = this.view.getFloat64(this.at, true);
    this.at += 8;
    return v;
  }

  i128(): bigint {
    if (this.bytes.length - this.at < 16) {
      throw new VisualizationError("the answer ends early");
    }
    const lo = this.view.getBigUint64(this.at, true);
    const hi = this.view.getBigInt64(this.at + 8, true);
    this.at += 16;
    return (hi << 64n) | lo;
  }

  text(maxLen: number, what: string): string {
    const len = this.u32();
    if (len > maxLen) {
      throw new VisualizationError(`${what} is ${len} bytes, past the ${maxLen}-byte limit`);
    }
    try {
      return UTF8_DECODE.decode(this.take(len));
    } catch {
      throw new VisualizationError(`${what} is not valid UTF-8`);
    }
  }

  maybe<T>(what: string, fn: () => T): T | undefined {
    return this.flag(what) ? fn() : undefined;
  }

  color(what: string): string {
    const raw = this.u32();
    const upper = raw >>> 24;
    const rgb = raw & 0xff_ffff;
    if (upper === 0) return `#${rgb.toString(16).padStart(6, "0")}`;
    if (upper === 1 && rgb === 0) return "none";
    if (upper === 2 && rgb === 0) return "transparent";
    throw new VisualizationError(`${what} has invalid color 0x${raw.toString(16)}`);
  }
}

interface Totals {
  shapes: number;
  pixels: number;
  points: number;
  characters: number;
}

function addChars(totals: Totals, len: number) {
  totals.characters += len;
  if (totals.characters > MAX_CHARACTERS) {
    throw new VisualizationError(`drawing exceeds ${MAX_CHARACTERS} characters`);
  }
}

function checkFinite(v: number, what: string): number {
  if (!Number.isFinite(v)) {
    throw new VisualizationError(`${what} must be finite, not ${v}`);
  }
  return v;
}

function checkNonNeg(v: number, what: string): number {
  if (!Number.isFinite(v) || v < 0) {
    throw new VisualizationError(`${what} must be finite and non-negative, not ${v}`);
  }
  return v;
}

function checkSide(v: number, what: string): number {
  if (!Number.isFinite(v) || v < 1 || v > MAX_SIDE) {
    throw new VisualizationError(`${what} must be between 1 and ${MAX_SIDE}, not ${v}`);
  }
  return v;
}

function readControl(r: Reader, seen: Set<string>): Control {
  const name = r.text(MAX_CONTROL_NAME, "control name");
  if (name.trim() === "") {
    throw new VisualizationError("control name cannot be empty");
  }
  if (seen.has(name)) {
    throw new VisualizationError(`duplicate control \`${name}\``);
  }
  seen.add(name);
  const kind = r.byte();
  if (kind === 0) {
    const least = r.f64();
    const most = r.f64();
    const now = r.f64();
    if (
      !Number.isFinite(least) ||
      !Number.isFinite(most) ||
      !Number.isFinite(now) ||
      !(least < most) ||
      now < least ||
      now > most
    ) {
      throw new VisualizationError(`slider \`${name}\` has invalid range`);
    }
    return { kind: "slider", name, least, most, now };
  }
  if (kind === 1) {
    return { kind: "toggle", name, now: r.flag("toggle value") };
  }
  if (kind === 2) {
    const now = r.u32();
    const count = r.u32();
    if (count === 0 || count > MAX_CHOICES) {
      throw new VisualizationError(`choice \`${name}\` must have 1 to ${MAX_CHOICES} options`);
    }
    if (now >= count) {
      throw new VisualizationError(`choice \`${name}\` selects option ${now} of ${count}`);
    }
    const options: string[] = [];
    for (let i = 0; i < count; i++) {
      options.push(r.text(MAX_CONTROL_NAME, "choice option"));
    }
    const chosen = options[now];
    if (chosen === undefined) {
      throw new VisualizationError(`choice \`${name}\` selects option ${now} of ${count}`);
    }
    return { kind: "choice", name, options, now: chosen };
  }
  throw new VisualizationError(`control \`${name}\` has unknown kind ${kind}`);
}

function parseRowIndex(path: string): number | undefined {
  const m = /^rows\[(\d+)\]$/u.exec(path);
  if (!m) return undefined;
  const n = Number(m[1]);
  return Number.isSafeInteger(n) ? n : undefined;
}

const MIN_I128 = -(1n << 127n);
const MAX_I128 = (1n << 127n) - 1n;

function extrapolateTimeAxis(
  x: number,
  boxWidth: number,
  fromNs: bigint,
  toNs: bigint,
  drawingWidth: number,
): { fromNs: string; toNs: string } {
  if (fromNs >= toNs || (x === 0 && boxWidth === drawingWidth) || boxWidth <= 0) {
    return { fromNs: String(fromNs), toNs: String(toNs) };
  }
  const perPx = Number(toNs - fromNs) / boxWidth;
  const leftDelta = Math.trunc(x * perPx);
  const rightDelta = Math.trunc((drawingWidth - (x + boxWidth)) * perPx);
  if (!Number.isFinite(leftDelta) || !Number.isFinite(rightDelta)) {
    return { fromNs: String(fromNs), toNs: String(toNs) };
  }
  const left = BigInt(leftDelta);
  const right = BigInt(rightDelta);
  if (left < MIN_I128 || left > MAX_I128 || right < MIN_I128 || right > MAX_I128) {
    return { fromNs: String(fromNs), toNs: String(toNs) };
  }
  const start = fromNs - left;
  const end = toNs + right;
  return start < end && start >= MIN_I128 && end <= MAX_I128
    ? { fromNs: String(start), toNs: String(end) }
    : { fromNs: String(fromNs), toNs: String(toNs) };
}

function buildBands(targets: [number, number, number, number, number][]): Band[] {
  targets.sort((a, b) => a[1] - b[1] || a[0] - b[0]);
  const bands: Band[] = [];
  for (const [x0, y0, x1, y1, row] of targets) {
    let band = bands.at(-1);
    if (!band || band.top !== y0) {
      band = { top: y0, end: y1, spans: [] };
      bands.push(band);
    }
    const prevEnd = band.spans.at(-1)?.[1] ?? 0;
    const left = Math.max(prevEnd, x0);
    if (x1 > left) {
      band.spans.push([left, x1, row]);
    }
  }
  return bands.filter((b) => b.spans.length > 0);
}

function readPoints(r: Reader, minCoords: number, totals: Totals, what: string): Float64Array {
  const n = r.u32();
  if (n < minCoords || n % 2 !== 0) {
    throw new VisualizationError(
      `${what} must have an even count >= ${minCoords} of coordinates, not ${n}`,
    );
  }
  totals.points += n;
  if (totals.points > MAX_POINTS) {
    throw new VisualizationError(`drawing exceeds ${MAX_POINTS} coordinates`);
  }
  const out = new Float64Array(n);
  for (let i = 0; i < n; i++) {
    out[i] = checkFinite(r.f64(), what);
  }
  return out;
}

/**
 * Decodes and validates a `microscope_visual_v1` guest answer.
 * Pass `rowCount` for dashboard panels so marks derive `bands` and `timeAxis`.
 */
export function decodeAnswer(bytes: Uint8Array, rowCount?: number): VisualAnswer {
  if (rowCount !== undefined && (!Number.isSafeInteger(rowCount) || rowCount < 0)) {
    throw new VisualizationError("invalid input row count");
  }
  const r = new Reader(bytes);
  const controls: Control[] = [];

  let tag = r.byte();
  if (tag === 2) {
    const count = r.u32();
    if (count > MAX_CONTROLS) {
      throw new VisualizationError(`too many controls: ${count} (limit ${MAX_CONTROLS})`);
    }
    const seen = new Set<string>();
    for (let i = 0; i < count; i++) {
      controls.push(readControl(r, seen));
    }
    tag = r.byte();
  }

  if (tag === 1) {
    const rest = r.take(r.remaining);
    if (rest.length > MOST_TEXT) {
      throw new VisualizationError(
        `error message is ${rest.length} bytes, past the ${MOST_TEXT}-byte limit`,
      );
    }
    try {
      return { kind: "error", controls, message: UTF8_DECODE.decode(rest) };
    } catch {
      throw new VisualizationError("error message is not valid UTF-8");
    }
  }

  if (tag !== 0) {
    throw new VisualizationError(`unknown answer tag ${tag}`);
  }

  const width = checkSide(r.f64(), "drawing width");
  const height = checkSide(r.f64(), "drawing height");
  const totals: Totals = { shapes: 0, pixels: 0, points: 0, characters: 0 };
  const caption = r.maybe("caption flag", () => r.text(MOST_TEXT, "caption"));
  if (caption !== undefined) addChars(totals, caption.length);

  let timeAxis: { fromNs: string; toNs: string } | undefined;
  const targets: [number, number, number, number, number][] | undefined =
    rowCount === undefined ? undefined : [];

  const readMarks = (depth: number, collectTargets?: typeof targets): Shape[] => {
    if (depth > MAX_DEPTH) {
      throw new VisualizationError(`groups nest deeper than ${MAX_DEPTH}`);
    }
    const count = r.u32();
    if (count > MOST_SHAPES) {
      throw new VisualizationError(`drawing holds ${count} shapes, past the ${MOST_SHAPES} limit`);
    }
    const out: Shape[] = [];
    for (let i = 0; i < count; i++) {
      totals.shapes += 1;
      if (totals.shapes > MOST_SHAPES) {
        throw new VisualizationError(`drawing exceeds ${MOST_SHAPES} shapes`);
      }

      const fill = r.maybe("fill flag", () => r.color("fill"));
      const stroke = r.maybe("stroke flag", () => r.color("stroke"));
      const strokeWidth = r.maybe("stroke width flag", () => {
        const w = r.f64();
        if (!Number.isFinite(w) || w <= 0) {
          throw new VisualizationError(`invalid stroke width ${w}`);
        }
        return w;
      });
      const opacity = r.maybe("opacity flag", () => {
        const o = r.f64();
        if (!Number.isFinite(o) || o < 0 || o > 1) {
          throw new VisualizationError(`invalid opacity ${o}`);
        }
        return o;
      });

      const dashLen = r.u32();
      if (dashLen > 64) {
        throw new VisualizationError(`dash array too long: ${dashLen}`);
      }
      const dash: number[] = [];
      for (let d = 0; d < dashLen; d++) {
        const v = r.f64();
        if (!Number.isFinite(v) || v < 0) {
          throw new VisualizationError(`invalid dash value ${v}`);
        }
        dash.push(v);
      }
      if (dash.length > 0 && !dash.some((v) => v > 0)) {
        throw new VisualizationError("dash array must include a positive length");
      }

      const title = r.maybe("tooltip flag", () => r.text(MOST_TEXT, "tooltip"));
      if (title !== undefined) addChars(totals, title.length);

      const meaningTag = r.byte();
      let showsPath: string | undefined;
      let showsTime: [bigint, bigint] | undefined;
      if (meaningTag === 1) {
        const path = r.text(MAX_SELECT_PATH, "select path");
        if (!isSelectPath(path)) {
          throw new VisualizationError(`invalid select path \`${path}\``);
        }
        addChars(totals, path.length);
        showsPath = path;
      } else if (meaningTag === 2) {
        const fromNs = r.i128();
        const toNs = r.i128();
        if (fromNs >= toNs) {
          throw new VisualizationError("time axis must run forwards");
        }
        showsTime = [fromNs, toNs];
      } else if (meaningTag !== 0) {
        throw new VisualizationError(`unknown meaning tag ${meaningTag}`);
      }

      const style = {
        ...(fill !== undefined && { fill }),
        ...(stroke !== undefined && { stroke }),
        ...(strokeWidth !== undefined && { strokeWidth }),
        ...(opacity !== undefined && { opacity }),
        ...(dash.length > 0 && { dash }),
        ...(title !== undefined && { title }),
      };

      const shapeTag = r.byte();
      let shape: Shape;
      switch (shapeTag) {
        case 0: {
          const x = checkFinite(r.f64(), "rect x");
          const y = checkFinite(r.f64(), "rect y");
          const w = checkNonNeg(r.f64(), "rect width");
          const h = checkNonNeg(r.f64(), "rect height");
          const radius = checkNonNeg(r.f64(), "rect radius");
          shape = {
            type: "rect",
            x,
            y,
            width: w,
            height: h,
            ...(radius > 0 && { radius }),
            ...style,
          };
          break;
        }
        case 1:
          shape = {
            type: "circle",
            x: checkFinite(r.f64(), "circle x"),
            y: checkFinite(r.f64(), "circle y"),
            r: checkNonNeg(r.f64(), "circle radius"),
            ...style,
          };
          break;
        case 2:
          shape = {
            type: "line",
            x1: checkFinite(r.f64(), "line x1"),
            y1: checkFinite(r.f64(), "line y1"),
            x2: checkFinite(r.f64(), "line x2"),
            y2: checkFinite(r.f64(), "line y2"),
            ...style,
          };
          break;
        case 3:
          shape = {
            type: "polyline",
            points: readPoints(r, 4, totals, "polyline"),
            ...style,
          };
          break;
        case 4:
          shape = {
            type: "polygon",
            points: readPoints(r, 6, totals, "polygon"),
            ...style,
          };
          break;
        case 5: {
          const d = r.text(MAX_PATH, "path data");
          if (!isPathData(d)) {
            throw new VisualizationError("invalid SVG path data");
          }
          addChars(totals, d.length);
          shape = { type: "path", d, ...style };
          break;
        }
        case 6: {
          const x = checkFinite(r.f64(), "text x");
          const y = checkFinite(r.f64(), "text y");
          const text = r.text(MOST_TEXT, "text");
          addChars(totals, text.length);
          const size = checkNonNeg(r.f64(), "text size");
          const weight = r.u32();
          if (weight !== 0 && (weight < 1 || weight > 1000)) {
            throw new VisualizationError(`invalid font weight ${weight}`);
          }
          const flags = r.byte();
          if ((flags & ~0x0f) !== 0) {
            throw new VisualizationError(`invalid text flags 0x${flags.toString(16)}`);
          }
          const mono = (flags & 1) !== 0;
          const anchorCode = (flags >> 1) & 3;
          const anchor = (["start", "middle", "end"] as const)[anchorCode];
          if (anchor === undefined) {
            throw new VisualizationError(`invalid text anchor ${anchorCode}`);
          }
          const middleBaseline = (flags & 8) !== 0;
          shape = {
            type: "text",
            x,
            y,
            text,
            ...(size > 0 && { size }),
            ...(weight > 0 && { weight }),
            ...(mono && { family: "mono" as const }),
            anchor,
            ...(middleBaseline && { baseline: "middle" as const }),
            ...style,
          };
          break;
        }
        case 7: {
          const x = checkFinite(r.f64(), "group x");
          const y = checkFinite(r.f64(), "group y");
          const shapes = readMarks(depth + 1);
          shape = { type: "group", x, y, shapes, ...style };
          break;
        }
        case 8: {
          const x = checkFinite(r.f64(), "image x");
          const y = checkFinite(r.f64(), "image y");
          const w = checkNonNeg(r.f64(), "image width");
          const h = checkNonNeg(r.f64(), "image height");
          const columns = r.u32();
          const rows = r.u32();
          if (columns === 0 || rows === 0) {
            throw new VisualizationError("image columns and rows must be at least 1");
          }
          const pixelCount = columns * rows;
          if (!Number.isSafeInteger(pixelCount)) {
            throw new VisualizationError("image dimensions overflow");
          }
          totals.pixels += pixelCount;
          if (totals.pixels > MOST_PIXELS) {
            throw new VisualizationError(`drawing exceeds ${MOST_PIXELS} image pixels`);
          }
          const smooth = r.flag("image smooth flag");
          const byteLen = r.u32();
          const expected = pixelCount * 4;
          if (byteLen !== expected) {
            throw new VisualizationError(
              `image pixels are ${byteLen} bytes, expected ${expected} for ${columns}x${rows}`,
            );
          }
          const pixels = r.take(byteLen).slice();
          shape = {
            type: "image",
            x,
            y,
            width: w,
            height: h,
            columns,
            rows,
            ...(smooth && { smooth: true }),
            pixels,
            ...style,
          };
          break;
        }
        default:
          throw new VisualizationError(`unknown shape tag ${shapeTag}`);
      }

      if (showsTime !== undefined) {
        if (shape.type !== "rect") {
          throw new VisualizationError("shows_time is only valid on a rect mark");
        }
        if (rowCount !== undefined) {
          timeAxis = extrapolateTimeAxis(shape.x, shape.width, showsTime[0], showsTime[1], width);
        }
        continue;
      }

      if (showsPath !== undefined) {
        const row =
          rowCount !== undefined && collectTargets && shape.type === "rect"
            ? parseRowIndex(showsPath)
            : undefined;
        if (
          row !== undefined &&
          collectTargets &&
          rowCount !== undefined &&
          shape.type === "rect"
        ) {
          if (row >= rowCount) {
            throw new VisualizationError(`mark references row ${row}, past the ${rowCount} rows`);
          }
          collectTargets.push([
            shape.x,
            shape.y,
            shape.x + shape.width,
            shape.y + shape.height,
            row,
          ]);
          if (fill === undefined && stroke === undefined) {
            continue;
          }
        } else {
          shape.select = showsPath;
        }
      }

      out.push(shape);
    }
    return out;
  };

  const shapes = readMarks(0, targets);
  if (r.remaining !== 0) {
    throw new VisualizationError(`${r.remaining} trailing byte(s) after drawing`);
  }

  const bands = targets && targets.length > 0 ? buildBands(targets) : undefined;
  const visualization: Visualization = {
    type: "visualization",
    width,
    height,
    shapes,
    ...(caption !== undefined && { caption }),
    ...(timeAxis !== undefined && { timeAxis }),
    ...(bands !== undefined && { bands }),
  };

  return { kind: "drawing", controls, visualization };
}

const sameZone = (a: [bigint, string] | null, b: [bigint, string] | null) =>
  a?.[0] === b?.[0] && a?.[1] === b?.[1];

/**
 * Computes time-zone offset transitions covering the instants in `timesNs` so
 * Wasm guests need no tzdata.
 */
export function zonesFor(
  timesNs: readonly bigint[],
  utc: boolean,
  extentNs = 0n,
): [bigint, bigint, string][] {
  const seed = timesNs[0];
  if (utc || seed === undefined) return [];
  let first = seed;
  let last = seed;
  for (const t of timesNs) {
    if (t < first) first = t;
    if (t > last) last = t;
  }
  const hour = 3_600_000_000_000n;
  const short = new Intl.DateTimeFormat("en-US", { timeZoneName: "short" });
  const at = (ns: bigint): [bigint, string] | null => {
    const date = new Date(Number(ns / 1_000_000n));
    if (Number.isNaN(date.getTime())) return null;
    const offset = -BigInt(Math.round(date.getTimezoneOffset() * 60_000)) * 1_000_000n;
    const name =
      short.formatToParts(date).find((part) => part.type === "timeZoneName")?.value ?? "UTC";
    return [offset, name];
  };
  const span = last - first;
  const beyond = 48n * hour + (extentNs > span ? extentNs : span);
  const from = first - beyond;
  const to = last + beyond;
  const step = (to - from) / 20_000n > hour ? (to - from) / 20_000n : hour;
  let before = from;
  let held = at(from);
  const found: [bigint, bigint, string][] = held ? [[from, held[0], held[1]]] : [];
  for (let ns = from + step; ns <= to; ns += step) {
    const now = at(ns);
    if (now && !sameZone(now, held)) {
      let low = before;
      let high = ns;
      while (high - low > 1_000_000n) {
        const mid = (low + high) / 2n;
        if (sameZone(at(mid), held)) low = mid;
        else high = mid;
      }
      found.push([(high / 1_000_000n) * 1_000_000n, now[0], now[1]]);
    }
    before = ns;
    if (now) held = now;
  }
  return found;
}
