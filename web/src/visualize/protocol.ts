//! Host-side implementation of `microscope_visual_v1` in TypeScript.
//!
//! Mirrors `crates/microscope-visual`: encodes inputs (including columnar tables,
//! enums, and maps), reads the `microscope.visualizers` custom section, and
//! strictly decodes and validates untrusted guest answers into `Visualization`s
//! and host-managed `Control`s.

import {
  type ColumnarColumn,
  type ColumnarTable,
  columnarTable,
  type RawVisualValue,
  rawVisualValue,
  type VisualEnum,
  visualEnum,
  visualHost,
  type VisualMap,
  visualMap,
  type VisualTypedArray,
} from "./host";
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

export {
  type ColumnarColumn,
  type ColumnarTable,
  columnarTable,
  type RawVisualValue,
  rawVisualValue,
  type VisualEnum,
  visualEnum,
  type VisualMap,
  visualMap,
  type VisualTypedArray,
};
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

export type VisualValue =
  | null
  | boolean
  | number
  | bigint
  | string
  | VisualValue[]
  | VisualTypedArray
  | { [member: string]: VisualValue };

export type Control =
  | { kind: "slider"; name: string; least: number; most: number; now: number }
  | { kind: "toggle"; name: string; now: boolean }
  | { kind: "choice"; name: string; options: string[]; now: string };

export type VisualAnswer =
  | { kind: "drawing"; controls: Control[]; visualization: Visualization }
  | { kind: "error"; controls: Control[]; message: string };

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

const UTF8_DECODE = new TextDecoder("utf-8", { fatal: true });

export function isSelectPath(value: string): boolean {
  return (
    value.length > 0 &&
    value.length <= MAX_SELECT_PATH &&
    /^(?:[A-Za-z_][A-Za-z0-9_]*|\[\d+\])(?:\.[A-Za-z_][A-Za-z0-9_]*|\[\d+\])*$/u.test(value)
  );
}

/** Encodes a host message into `microscope_visual_v1` binary input bytes via `visual-host.wasm`. */
export function encodeValue(value: unknown): Uint8Array {
  return visualHost().encodeValue(value);
}

const MAX_VALUE_DEPTH = 64;

/** Decodes a `microscope_visual_v1` binary value (symmetric with `encodeValue`). */
export function decodeValue(bytes: Uint8Array): VisualValue {
  const r = new Reader(bytes);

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
      case 5:
        return r.u128();
      case 6:
        return r.text(Number.POSITIVE_INFINITY, "value string");
      case 7: {
        const count = r.u32();
        const items: VisualValue[] = [];
        for (let i = 0; i < count; i++) items.push(read(depth + 1));
        return items;
      }
      case 8: {
        const count = r.u32();
        const record: { [member: string]: VisualValue } = {};
        for (let i = 0; i < count; i++) {
          const name = r.text(Number.POSITIVE_INFINITY, "value string");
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
        if (Kind === undefined) throw new VisualizationError(`unknown array kind ${kindIdx}`);
        const byteLen = r.u32();
        if (byteLen % Kind.BYTES_PER_ELEMENT !== 0) {
          throw new VisualizationError(
            `array byte length ${byteLen} is not a multiple of ${Kind.BYTES_PER_ELEMENT}`,
          );
        }
        // Copy into a dedicated aligned buffer so it neither misaligns nor retains the frame.
        return new Kind(r.take(byteLen).slice().buffer);
      }
      case 10: {
        const rowCount = r.u32();
        const colCount = r.u32();
        if (colCount > 4_096 || rowCount > 1_000_000) {
          throw new VisualizationError(`table dimensions ${rowCount}x${colCount} exceed limit`);
        }
        if (colCount > 0 && rowCount > 0 && r.remaining < colCount) {
          throw new VisualizationError("the answer ends early");
        }
        const readBitmap = (bits: number): boolean[] => {
          const raw = r.take(Math.ceil(bits / 8));
          const out: boolean[] = [];
          for (let i = 0; i < bits; i++) {
            out.push((((raw[i >> 3] ?? 0) >> (i & 7)) & 1) === 1);
          }
          return out;
        };
        const readValidity = (): boolean[] | null =>
          r.flag("column validity") ? readBitmap(rowCount) : null;
        const setCell = (
          row: { [member: string]: VisualValue },
          name: string,
          val: VisualValue,
        ) => {
          Object.defineProperty(row, name, {
            value: val,
            enumerable: true,
            writable: true,
            configurable: true,
          });
        };
        const rows: { [member: string]: VisualValue }[] = Array.from(
          { length: rowCount },
          () => ({}),
        );
        for (let c = 0; c < colCount; c++) {
          const name = r.text(Number.POSITIVE_INFINITY, "column name");
          const kind = r.byte();
          switch (kind) {
            case 0:
              for (let i = 0; i < rowCount; i++)
                setCell(rows[i] as Record<string, VisualValue>, name, null);
              break;
            case 1: {
              const valid = readValidity();
              for (let i = 0; i < rowCount; i++) {
                const v = r.f64();
                setCell(
                  rows[i] as Record<string, VisualValue>,
                  name,
                  valid && !valid[i] ? null : v,
                );
              }
              break;
            }
            case 2: {
              const valid = readValidity();
              for (let i = 0; i < rowCount; i++) {
                const v = r.i128();
                setCell(
                  rows[i] as Record<string, VisualValue>,
                  name,
                  valid && !valid[i] ? null : v,
                );
              }
              break;
            }
            case 3: {
              const valid = readValidity();
              const vals = readBitmap(rowCount);
              for (let i = 0; i < rowCount; i++) {
                setCell(
                  rows[i] as Record<string, VisualValue>,
                  name,
                  valid && !valid[i] ? null : (vals[i] ?? false),
                );
              }
              break;
            }
            case 4: {
              const valid = readValidity();
              const offsets: number[] = [];
              let prev = 0;
              const readOffset = (i: number) => {
                const off = r.u32();
                if ((i === 0 && off !== 0) || off < prev) {
                  throw new VisualizationError("string offsets are not monotonic");
                }
                prev = off;
                return off;
              };
              for (let i = 0; i <= rowCount; i++) offsets.push(readOffset(i));
              const raw = r.take(prev);
              for (let i = 0; i < rowCount; i++) {
                const cell =
                  valid && !valid[i]
                    ? null
                    : UTF8_DECODE.decode(raw.subarray(offsets[i] ?? 0, offsets[i + 1] ?? 0));
                setCell(rows[i] as Record<string, VisualValue>, name, cell);
              }
              break;
            }
            case 5:
              for (let i = 0; i < rowCount; i++) {
                setCell(rows[i] as Record<string, VisualValue>, name, read(depth + 1));
              }
              break;
            default:
              throw new VisualizationError(`unknown column kind ${kind}`);
          }
        }
        return rows;
      }
      case 11: {
        const name = r.flag("enum name flag")
          ? r.text(Number.POSITIVE_INFINITY, "value string")
          : null;
        return { name, value: read(depth + 1) };
      }
      case 12: {
        const count = r.u32();
        const entries: VisualValue[] = [];
        for (let i = 0; i < count; i++) entries.push([read(depth + 1), read(depth + 1)]);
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

  private need(n: number) {
    if (n < 0 || n > this.bytes.length - this.at) {
      throw new VisualizationError("the answer ends early");
    }
  }

  take(n: number): Uint8Array {
    this.need(n);
    const slice = this.bytes.subarray(this.at, this.at + n);
    this.at += n;
    return slice;
  }

  byte(): number {
    this.need(1);
    return this.bytes[this.at++] as number;
  }

  flag(what: string): boolean {
    const b = this.byte();
    if (b === 0 || b === 1) return b === 1;
    throw new VisualizationError(`${what} must be 0 or 1, not ${b}`);
  }

  u32(): number {
    this.need(4);
    const v = this.view.getUint32(this.at, true);
    this.at += 4;
    return v;
  }

  f64(): number {
    this.need(8);
    const v = this.view.getFloat64(this.at, true);
    this.at += 8;
    return v;
  }

  finite(what: string): number {
    const v = this.f64();
    if (!Number.isFinite(v)) throw new VisualizationError(`${what} must be finite, not ${v}`);
    return v;
  }

  nonNeg(what: string): number {
    const v = this.f64();
    if (!Number.isFinite(v) || v < 0) {
      throw new VisualizationError(`${what} must be finite and non-negative, not ${v}`);
    }
    return v;
  }

  side(what: string): number {
    const v = this.f64();
    if (!Number.isFinite(v) || v < 1 || v > MAX_SIDE) {
      throw new VisualizationError(`${what} must be between 1 and ${MAX_SIDE}, not ${v}`);
    }
    return v;
  }

  i128(): bigint {
    this.need(16);
    const lo = this.view.getBigUint64(this.at, true);
    const hi = this.view.getBigInt64(this.at + 8, true);
    this.at += 16;
    return (hi << 64n) | lo;
  }

  u128(): bigint {
    this.need(16);
    const lo = this.view.getBigUint64(this.at, true);
    const hi = this.view.getBigUint64(this.at + 8, true);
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
  for (let i = 0; i < n; i++) out[i] = r.finite(what);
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
    for (let i = 0; i < count; i++) controls.push(readControl(r, seen));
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

  const width = r.side("drawing width");
  const height = r.side("drawing height");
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
      for (let d = 0; d < dashLen; d++) dash.push(r.nonNeg("dash value"));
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
        if (!isSelectPath(path)) throw new VisualizationError(`invalid select path \`${path}\``);
        addChars(totals, path.length);
        showsPath = path;
      } else if (meaningTag === 2) {
        const fromNs = r.i128();
        const toNs = r.i128();
        if (fromNs >= toNs) throw new VisualizationError("time axis must run forwards");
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
          const x = r.finite("rect x");
          const y = r.finite("rect y");
          const w = r.nonNeg("rect width");
          const h = r.nonNeg("rect height");
          const radius = r.nonNeg("rect radius");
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
            x: r.finite("circle x"),
            y: r.finite("circle y"),
            r: r.nonNeg("circle radius"),
            ...style,
          };
          break;
        case 2:
          shape = {
            type: "line",
            x1: r.finite("line x1"),
            y1: r.finite("line y1"),
            x2: r.finite("line x2"),
            y2: r.finite("line y2"),
            ...style,
          };
          break;
        case 3:
          shape = { type: "polyline", points: readPoints(r, 4, totals, "polyline"), ...style };
          break;
        case 4:
          shape = { type: "polygon", points: readPoints(r, 6, totals, "polygon"), ...style };
          break;
        case 5: {
          const d = r.text(MAX_PATH, "path data");
          if (!isPathData(d)) throw new VisualizationError("invalid SVG path data");
          addChars(totals, d.length);
          shape = { type: "path", d, ...style };
          break;
        }
        case 6: {
          const x = r.finite("text x");
          const y = r.finite("text y");
          const text = r.text(MOST_TEXT, "text");
          addChars(totals, text.length);
          const size = r.nonNeg("text size");
          const weight = r.u32();
          if (weight !== 0 && (weight < 1 || weight > 1000)) {
            throw new VisualizationError(`invalid font weight ${weight}`);
          }
          const flags = r.byte();
          if ((flags & ~0x0f) !== 0) {
            throw new VisualizationError(`invalid text flags 0x${flags.toString(16)}`);
          }
          const anchorCode = (flags >> 1) & 3;
          const anchor = (["start", "middle", "end"] as const)[anchorCode];
          if (anchor === undefined) {
            throw new VisualizationError(`invalid text anchor ${anchorCode}`);
          }
          shape = {
            type: "text",
            x,
            y,
            text,
            ...(size > 0 && { size }),
            ...(weight > 0 && { weight }),
            ...((flags & 1) !== 0 && { family: "mono" as const }),
            anchor,
            ...((flags & 8) !== 0 && { baseline: "middle" as const }),
            ...style,
          };
          break;
        }
        case 7:
          shape = {
            type: "group",
            x: r.finite("group x"),
            y: r.finite("group y"),
            shapes: readMarks(depth + 1),
            ...style,
          };
          break;
        case 8: {
          const x = r.finite("image x");
          const y = r.finite("image y");
          const w = r.nonNeg("image width");
          const h = r.nonNeg("image height");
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
          shape = {
            type: "image",
            x,
            y,
            width: w,
            height: h,
            columns,
            rows,
            ...(smooth && { smooth: true }),
            pixels: r.take(byteLen).slice(),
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
