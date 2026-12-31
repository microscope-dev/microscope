//! Lazy-loaded `visual-host.wasm` bridge for projections, fitting, decimation,
//! and `microscope_visual_v1` binary input encoding.

import { createSignal } from "solid-js";

import visualHostUrl from "../../generated/visual-host.wasm?url";
import type { Column, Result } from "../dashboards/model";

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

export interface RawVisualValue {
  readonly [RAW_TAG]: true;
  readonly bytes: Uint8Array;
}

export function rawVisualValue(bytes: Uint8Array): RawVisualValue {
  return { [RAW_TAG]: true, bytes };
}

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

export interface VisualEnum {
  readonly [ENUM_TAG]: true;
  readonly name: string | null;
  readonly value: unknown;
}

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

export interface Fit {
  role: string;
  optional: boolean;
  column?: number;
  problem?: "missing" | "ambiguous" | "numeric" | "timestamp" | "ms";
}

export interface ProfileSummaryRow {
  name: string;
  self: number;
  inclusive: number;
  baseline?: number;
}

export interface PrepareHostRequest {
  mark: string;
  fields: Record<string, string>;
  result: Result;
  width: number;
  offset: number;
  height: number;
  viewportHeight?: number;
  focus?: string;
  options?: Record<string, unknown>;
  custom?: boolean;
  cache?: boolean;
}

export interface PrepareHostResponse {
  indices: number[];
  height: number;
  rowCount: number;
  times: bigint[];
  profileRows?: ProfileSummaryRow[];
  inputBytes: Uint8Array;
}

export interface Decimated {
  xs: Float64Array;
  ys: Float64Array;
  indices: Uint32Array;
  length: number;
  merged: boolean;
}

interface VisualHostExports {
  memory: WebAssembly.Memory;
  vh_input: (len: number) => number;
  vh_fit: () => number;
  vh_put_result: (id: number) => number;
  vh_prepare: () => number;
  vh_decimate: () => number;
  vh_encode_value: (jsonLen: number) => number;
  vh_output: () => number;
  vh_output_len: () => number;
  vh_binary: () => number;
  vh_binary_len: () => number;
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

const UTF8_ENCODE = new TextEncoder();
const UTF8_DECODE = new TextDecoder("utf-8");

export class VisualHost {
  private readonly exports: VisualHostExports;
  private readonly resultIds = new WeakMap<Result, number>();
  private readonly cachedOrder: number[] = [];
  private nextResultId = 1;

  constructor(instance: WebAssembly.Instance) {
    this.exports = instance.exports as unknown as VisualHostExports;
  }

  private ensureResult(result: Result): number {
    const existing = this.resultIds.get(result);
    if (existing !== undefined && this.cachedOrder.includes(existing)) {
      return existing;
    }
    const id = this.nextResultId++;
    const encoded = UTF8_ENCODE.encode(JSON.stringify(result));
    this.writeInput(encoded);
    const status = this.exports.vh_put_result(id) >>> 0;
    if (status !== 0) {
      throw new Error(this.readOutput() || "visual-host put_result failed");
    }
    this.resultIds.set(result, id);
    this.cachedOrder.push(id);
    if (this.cachedOrder.length > 16) {
      this.cachedOrder.shift();
    }
    return id;
  }

  private writeInput(bytes: Uint8Array): void {
    const ptr = this.exports.vh_input(bytes.byteLength) >>> 0;
    new Uint8Array(this.exports.memory.buffer, ptr, bytes.byteLength).set(bytes);
  }

  private readOutput(): string {
    const ptr = this.exports.vh_output() >>> 0;
    const len = this.exports.vh_output_len() >>> 0;
    return UTF8_DECODE.decode(new Uint8Array(this.exports.memory.buffer, ptr, len));
  }

  private readBinary(): Uint8Array {
    const ptr = this.exports.vh_binary() >>> 0;
    const len = this.exports.vh_binary_len() >>> 0;
    return new Uint8Array(this.exports.memory.buffer, ptr, len).slice();
  }

  private callJson<T>(fn: () => number, payload: unknown): { json: T; binary: Uint8Array } {
    const encoded = UTF8_ENCODE.encode(JSON.stringify(payload));
    this.writeInput(encoded);
    const status = fn() >>> 0;
    const text = this.readOutput();
    if (status !== 0) {
      throw new Error(text || "visual-host call failed");
    }
    const json = (text ? JSON.parse(text) : null) as T;
    return { json, binary: this.readBinary() };
  }

  fit(mark: string, fields: Record<string, string>, columns: Column[]): Fit[] {
    return this.callJson<Fit[]>(() => this.exports.vh_fit(), { mark, fields, columns }).json;
  }

  prepare(req: PrepareHostRequest): PrepareHostResponse {
    const { result, cache = true, ...rest } = req;
    const payload = cache ? { ...rest, resultId: this.ensureResult(result) } : { ...rest, result };
    const { json, binary } = this.callJson<{
      indices: number[];
      height: number;
      rowCount: number;
      times: string[];
      profileRows?: ProfileSummaryRow[];
    }>(() => this.exports.vh_prepare(), payload);
    return {
      indices: json.indices,
      height: json.height,
      rowCount: json.rowCount,
      times: json.times.map(BigInt),
      ...(json.profileRows !== undefined && { profileRows: json.profileRows }),
      inputBytes: binary,
    };
  }

  decimate(
    xs: ArrayLike<number>,
    ys: ArrayLike<number>,
    x0: number,
    x1: number,
    columns: number,
  ): Decimated {
    const n = Math.min(xs.length, ys.length);
    const total = 28 + n * 16;
    const ptr = this.exports.vh_input(total) >>> 0;
    const view = new DataView(this.exports.memory.buffer, ptr, total);
    view.setFloat64(0, x0, true);
    view.setFloat64(8, x1, true);
    view.setFloat64(16, columns, true);
    view.setUint32(24, n, true);
    for (let i = 0; i < n; i++) {
      view.setFloat64(28 + i * 8, xs[i] ?? 0, true);
      view.setFloat64(28 + n * 8 + i * 8, ys[i] ?? Number.NaN, true);
    }
    const status = this.exports.vh_decimate() >>> 0;
    if (status !== 0) {
      throw new Error(this.readOutput() || "visual-host decimate failed");
    }
    const bin = this.readBinary();
    const outView = new DataView(bin.buffer, bin.byteOffset, bin.byteLength);
    const merged = outView.getUint8(0) === 1;
    const outLen = outView.getUint32(1, true);
    const outXs = new Float64Array(outLen);
    const outYs = new Float64Array(outLen);
    const outIdx = new Uint32Array(outLen);
    const xsOff = 5;
    const ysOff = xsOff + outLen * 8;
    const idxOff = ysOff + outLen * 8;
    for (let i = 0; i < outLen; i++) {
      outXs[i] = outView.getFloat64(xsOff + i * 8, true);
      outYs[i] = outView.getFloat64(ysOff + i * 8, true);
      outIdx[i] = outView.getUint32(idxOff + i * 4, true);
    }
    return { xs: outXs, ys: outYs, indices: outIdx, length: outLen, merged };
  }

  encodeValue(value: unknown): Uint8Array {
    const chunks: Uint8Array[] = [];
    let tailBytes = 0;
    const appendBytes = (bytes: Uint8Array): { off: number; len: number } => {
      const off = tailBytes;
      chunks.push(bytes);
      tailBytes += bytes.byteLength;
      return { off, len: bytes.byteLength };
    };

    const lower = (v: unknown): unknown => {
      if (v === null || v === undefined) return null;
      if (typeof v === "boolean" || typeof v === "string") return v;
      if (typeof v === "number") {
        if (Number.isNaN(v)) return { $vh: "f64", v: "NaN" };
        if (v === Number.POSITIVE_INFINITY) return { $vh: "f64", v: "Inf" };
        if (v === Number.NEGATIVE_INFINITY) return { $vh: "f64", v: "-Inf" };
        if (Object.is(v, -0)) return { $vh: "f64", v: "-0" };
        return v;
      }
      if (typeof v === "bigint") {
        return { $vh: "bigint", v: v.toString() };
      }
      if (Array.isArray(v)) {
        return v.map((item) => lower(item));
      }
      if (ArrayBuffer.isView(v)) {
        const kindIdx = KINDS.findIndex((ctor) => v instanceof ctor);
        if (kindIdx < 0) throw new TypeError("unsupported typed array");
        const view = new Uint8Array(v.buffer, v.byteOffset, v.byteLength);
        const { off, len } = appendBytes(view);
        return { $vh: "array", kind: kindIdx, off, len };
      }
      if (typeof v === "object") {
        if (RAW_TAG in v) {
          const { off, len } = appendBytes((v as RawVisualValue).bytes);
          return { $vh: "raw", off, len };
        }
        if (TABLE_TAG in v) {
          const table = v as ColumnarTable;
          const lowerColumn = (col: ColumnarColumn): Record<string, unknown> => {
            switch (col.kind) {
              case "nulls":
                return { name: col.name, kind: "nulls" };
              case "f64": {
                const view = new Uint8Array(
                  col.values.buffer,
                  col.values.byteOffset,
                  col.values.byteLength,
                );
                const { off, len } = appendBytes(view);
                const out: Record<string, unknown> = { name: col.name, kind: "f64", off, len };
                if (col.valid !== undefined) out.valid = col.valid;
                return out;
              }
              case "i128": {
                const out: Record<string, unknown> = {
                  name: col.name,
                  kind: "i128",
                  values: col.values.map((n) => n.toString()),
                };
                if (col.valid !== undefined) out.valid = col.valid;
                return out;
              }
              case "bool": {
                const out: Record<string, unknown> = {
                  name: col.name,
                  kind: "bool",
                  values: col.values,
                };
                if (col.valid !== undefined) out.valid = col.valid;
                return out;
              }
              case "str": {
                const out: Record<string, unknown> = {
                  name: col.name,
                  kind: "str",
                  values: col.values,
                };
                if (col.valid !== undefined) out.valid = col.valid;
                return out;
              }
              case "any":
                return {
                  name: col.name,
                  kind: "any",
                  values: col.values.map((item) => lower(item)),
                };
            }
          };
          return {
            $vh: "table",
            rowCount: table.rowCount,
            columns: table.columns.map((col) => lowerColumn(col)),
          };
        }
        if (ENUM_TAG in v) {
          const e = v as VisualEnum;
          return { $vh: "enum", name: e.name, value: lower(e.value) };
        }
        if (MAP_TAG in v) {
          const m = v as VisualMap;
          return { $vh: "map", entries: m.entries.map(([k, val]) => [lower(k), lower(val)]) };
        }
        const entries = Object.entries(v as Record<string, unknown>).filter(
          ([, member]) => member !== undefined,
        );
        return {
          $vh: "rec",
          entries: entries.map(([k, val]) => [k, lower(val)]),
        };
      }
      return null;
    };

    const jsonBytes = UTF8_ENCODE.encode(JSON.stringify(lower(value)));
    const total = jsonBytes.byteLength + tailBytes;
    const ptr = this.exports.vh_input(total) >>> 0;
    const mem = new Uint8Array(this.exports.memory.buffer, ptr, total);
    mem.set(jsonBytes, 0);
    let cursor = jsonBytes.byteLength;
    for (const chunk of chunks) {
      mem.set(chunk, cursor);
      cursor += chunk.byteLength;
    }
    const status = this.exports.vh_encode_value(jsonBytes.byteLength) >>> 0;
    if (status !== 0) {
      throw new Error(this.readOutput() || "visual-host encodeValue failed");
    }
    return this.readBinary();
  }
}

const [readyCount, setReadyCount] = createSignal(0);
let hostInstance: VisualHost | undefined;
let loadPromise: Promise<VisualHost> | undefined;

export function visualHostReady(): number {
  return readyCount();
}

export function isVisualHostLoaded(): boolean {
  return hostInstance !== undefined;
}

export function setVisualHostBytes(bytes: Uint8Array): VisualHost {
  const mod = new WebAssembly.Module(bytes as BufferSource);
  hostInstance = new VisualHost(new WebAssembly.Instance(mod, {}));
  if (typeof window !== "undefined") {
    setReadyCount((n) => n + 1);
  }
  return hostInstance;
}

export function ensureVisualHost(): Promise<VisualHost> {
  if (hostInstance) return Promise.resolve(hostInstance);
  loadPromise ??= fetch(visualHostUrl)
    .then(async (response) => {
      if (!response.ok) {
        throw new Error(`failed to load visual-host.wasm (${response.status})`);
      }
      const bytes = await response.arrayBuffer();
      const { instance } = await WebAssembly.instantiate(bytes, {});
      hostInstance = new VisualHost(instance);
      setReadyCount((n) => n + 1);
      return hostInstance;
    })
    .catch((error: unknown) => {
      loadPromise = undefined;
      throw error;
    });
  return loadPromise;
}

export function visualHost(): VisualHost {
  if (!hostInstance) {
    throw new Error("visual-host.wasm is not loaded yet; await ensureVisualHost() first");
  }
  return hostInstance;
}
