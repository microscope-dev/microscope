import { createSignal, untrack } from "solid-js";

import eventsSource from "../../../../views/visualizers-wasm/src/events.rs?raw";
import latencySource from "../../../../views/visualizers-wasm/src/latency_budget.rs?raw";
import profileSource from "../../../../views/visualizers-wasm/src/profile.rs?raw";
import seriesSource from "../../../../views/visualizers-wasm/src/series.rs?raw";
import summarySource from "../../../../views/visualizers-wasm/src/summary.rs?raw";
import visualizersUrl from "../../../generated/visualizers.wasm?url";
import {
  type ColumnarColumn,
  columnarTable,
  MAX_MODULE_BYTES,
  visualizerNames,
} from "../../visualize/protocol";
import type { VisualModule } from "../../visualize/sandbox";
import { markOf, type Result, type Rows, type Tree, type View } from "../model";
import { isFlame, project, roles, type Projection } from "./project";

export type Option = number | boolean | string;

export interface BuiltinPlugin {
  readonly kind: "builtin";
  readonly id: Projection;
  readonly wasmName: string;
  readonly projection: Projection;
  readonly options: Record<string, Option>;
  readonly sourceFile: string;
  readonly source: string;
}

export interface CustomPlugin {
  readonly kind: "custom";
  readonly id: string;
  readonly wasmName: string;
  readonly file: string;
  readonly digest: string;
  readonly wasm: Uint8Array;
  readonly projection?: undefined;
  readonly options?: undefined;
}

export type Plugin = BuiltinPlugin | CustomPlugin;

export interface WasmPluginFile {
  file: string;
  wasm: Uint8Array;
  digest?: string;
}

function positive(n: unknown): n is number {
  return typeof n === "number" && Number.isFinite(n) && n > 0;
}

export function validOption(value: unknown, fallback?: Option): value is Option {
  return (
    (fallback === undefined || typeof value === typeof fallback) &&
    (positive(value) || typeof value === "boolean" || typeof value === "string")
  );
}

const BUILTIN_META: Record<
  Projection,
  { wasmName: string; sourceFile: string; source: string; options: Record<string, Option> }
> = {
  line: { wasmName: "series", sourceFile: "series.rs", source: seriesSource, options: {} },
  bars: { wasmName: "series", sourceFile: "series.rs", source: seriesSource, options: {} },
  histogram: { wasmName: "series", sourceFile: "series.rs", source: seriesSource, options: {} },
  heatmap: { wasmName: "series", sourceFile: "series.rs", source: seriesSource, options: {} },
  latency: {
    wasmName: "latency-budget",
    sourceFile: "latency_budget.rs",
    source: latencySource,
    options: { above: 200 },
  },
  logs: { wasmName: "events", sourceFile: "events.rs", source: eventsSource, options: {} },
  traces: { wasmName: "events", sourceFile: "events.rs", source: eventsSource, options: {} },
  timeline: { wasmName: "events", sourceFile: "events.rs", source: eventsSource, options: {} },
  waterfall: { wasmName: "events", sourceFile: "events.rs", source: eventsSource, options: {} },
  flame: { wasmName: "profile", sourceFile: "profile.rs", source: profileSource, options: {} },
  differential: {
    wasmName: "profile",
    sourceFile: "profile.rs",
    source: profileSource,
    options: {},
  },
  tree: { wasmName: "profile", sourceFile: "profile.rs", source: profileSource, options: {} },
  functions: { wasmName: "profile", sourceFile: "profile.rs", source: profileSource, options: {} },
  comparison: {
    wasmName: "profile",
    sourceFile: "profile.rs",
    source: profileSource,
    options: {},
  },
  stat: { wasmName: "summary", sourceFile: "summary.rs", source: summarySource, options: {} },
  table: { wasmName: "summary", sourceFile: "summary.rs", source: summarySource, options: {} },
  ranked: { wasmName: "summary", sourceFile: "summary.rs", source: summarySource, options: {} },
  breakdown: { wasmName: "summary", sourceFile: "summary.rs", source: summarySource, options: {} },
};

export const bundled = new Map<string, BuiltinPlugin>();
for (const projection of Object.keys(roles) as Projection[]) {
  const meta = BUILTIN_META[projection];
  bundled.set(projection, {
    kind: "builtin",
    id: projection,
    wasmName: meta.wasmName,
    projection,
    options: meta.options,
    sourceFile: meta.sourceFile,
    source: meta.source,
  });
}

let builtinWasmPromise: Promise<{ digest: string; wasm: Uint8Array }> | undefined;

function simpleDigest(bytes: Uint8Array): string {
  // Deterministic 64-bit FNV-1a pair as a compact module cache key when the host did not send one.
  let h1 = 0xcbf29ce484222325n;
  let h2 = 0x84222325cbf29ce4n;
  const prime = 0x100000001b3n;
  const mask = 0xffff_ffff_ffff_ffffn;
  for (const byte of bytes) {
    h1 = ((h1 ^ BigInt(byte)) * prime) & mask;
    h2 = ((h2 ^ BigInt(byte ^ 0x5a)) * prime) & mask;
  }
  return `${h1.toString(16).padStart(16, "0")}${h2.toString(16).padStart(16, "0")}`;
}

export function loadBuiltinWasm(): Promise<{ digest: string; wasm: Uint8Array }> {
  builtinWasmPromise ??= fetch(visualizersUrl)
    .then(async (response) => {
      if (!response.ok) {
        throw new Error(`failed to load built-in visualizers (${response.status})`);
      }
      const wasm = new Uint8Array(await response.arrayBuffer());
      return { digest: `builtin:${simpleDigest(wasm)}`, wasm };
    })
    .catch((error: unknown) => {
      builtinWasmPromise = undefined;
      throw error;
    });
  return builtinWasmPromise;
}

export async function resolveVisualModule(pkg: Plugin): Promise<VisualModule> {
  if (pkg.kind === "custom") {
    return { name: pkg.wasmName, digest: pkg.digest, wasm: pkg.wasm };
  }
  const { digest, wasm } = await loadBuiltinWasm();
  return { name: pkg.wasmName, digest, wasm };
}

export function parseWasmPluginFile(entry: WasmPluginFile): CustomPlugin[] {
  const { file, wasm } = entry;
  if (wasm.byteLength === 0 || wasm.byteLength > MAX_MODULE_BYTES) {
    throw new Error(`${file}: module must be between 1 byte and ${MAX_MODULE_BYTES} bytes`);
  }
  const module = new WebAssembly.Module(wasm as BufferSource);
  const imports = WebAssembly.Module.imports(module);
  if (imports.length > 0) {
    throw new Error(
      `${file}: visualizer modules may not import host functions (found ${imports[0]?.module}.${imports[0]?.name})`,
    );
  }
  const names = visualizerNames(module);
  const digest = entry.digest ?? simpleDigest(wasm);
  return names.map((name) => ({
    kind: "custom" as const,
    id: name,
    wasmName: name,
    file,
    digest,
    wasm,
  }));
}

const [plugins, publish] = createSignal<ReadonlyMap<string, CustomPlugin>>(new Map());
export { plugins as customPlugins };
export const plugin = (id: string): Plugin | undefined => bundled.get(id) ?? plugins().get(id);
export const marks = () => [...bundled.keys(), ...plugins().keys()];

export function refresh(files: WasmPluginFile[]): string[] {
  const next = new Map<string, CustomPlugin>();
  const seen = new Set<string>();
  const errors: string[] = [];
  const previous = untrack(plugins);
  for (const file of files) {
    try {
      const items = parseWasmPluginFile(file);
      for (const item of items) {
        if (bundled.has(item.id)) {
          throw new Error(`cannot override built-in visualizer ${item.id}`);
        }
        if (seen.has(item.id)) {
          next.delete(item.id);
          throw new Error(`Duplicate visualizer ${item.id}`);
        }
        seen.add(item.id);
        const prior = previous.get(item.id);
        next.set(item.id, prior?.digest === item.digest ? prior : item);
      }
    } catch (error) {
      errors.push(`${file.file}: ${error instanceof Error ? error.message : String(error)}`);
    }
  }
  if (previous.size !== next.size || [...next].some(([id, item]) => previous.get(id) !== item)) {
    publish(next);
  }
  return errors;
}

function collectTimes(value: unknown, out: bigint[]): void {
  if (typeof value === "bigint") {
    if (value > 1_000_000_000_000_000_000n) out.push(value);
  } else if (typeof value === "string" && /^\d{18,20}$/u.test(value)) {
    out.push(BigInt(value));
  } else if (Array.isArray(value)) {
    for (const item of value) collectTimes(item, out);
  } else if (value && typeof value === "object" && !ArrayBuffer.isView(value)) {
    for (const item of Object.values(value)) collectTimes(item, out);
  }
}

function rowsToColumnar(result: Rows, times: bigint[]) {
  const n = result.rows.length;
  const columns: ColumnarColumn[] = result.columns.map((column, colIndex) => {
    if (column.type === "timestamp") {
      const values: bigint[] = [];
      const valid: boolean[] = [];
      let anyNull = false;
      for (const row of result.rows) {
        const cell = row[colIndex];
        if (typeof cell === "string" && /^-?\d{1,20}$/u.test(cell)) {
          const ns = BigInt(cell);
          values.push(ns);
          valid.push(true);
          times.push(ns);
        } else if (typeof cell === "number" && Number.isSafeInteger(cell)) {
          const ns = BigInt(cell);
          values.push(ns);
          valid.push(true);
          times.push(ns);
        } else {
          values.push(0n);
          valid.push(false);
          anyNull = true;
        }
      }
      return anyNull
        ? { name: column.name, kind: "i128", values, valid }
        : { name: column.name, kind: "i128", values };
    }
    if (
      column.type === "int" ||
      column.type === "float" ||
      column.type === "number" ||
      column.type === "duration"
    ) {
      const values = new Float64Array(n);
      const valid: boolean[] = [];
      let anyNull = false;
      for (let r = 0; r < n; r++) {
        const cell = result.rows[r]?.[colIndex];
        if (typeof cell === "number") {
          values[r] = cell;
          valid.push(true);
        } else {
          values[r] = 0;
          valid.push(false);
          anyNull = true;
        }
      }
      return anyNull
        ? { name: column.name, kind: "f64", values, valid }
        : { name: column.name, kind: "f64", values };
    }
    if (column.type === "bool" || column.type === "boolean") {
      const values: boolean[] = [];
      const valid: boolean[] = [];
      let anyNull = false;
      for (const row of result.rows) {
        const cell = row[colIndex];
        if (typeof cell === "boolean") {
          values.push(cell);
          valid.push(true);
        } else {
          values.push(false);
          valid.push(false);
          anyNull = true;
        }
      }
      return anyNull
        ? { name: column.name, kind: "bool", values, valid }
        : { name: column.name, kind: "bool", values };
    }
    if (column.type === "string") {
      const values: string[] = [];
      const valid: boolean[] = [];
      let anyNull = false;
      for (const row of result.rows) {
        const cell = row[colIndex];
        if (typeof cell === "string") {
          values.push(cell);
          valid.push(true);
        } else {
          values.push("");
          valid.push(false);
          anyNull = true;
        }
      }
      return anyNull
        ? { name: column.name, kind: "str", values, valid }
        : { name: column.name, kind: "str", values };
    }
    return {
      name: column.name,
      kind: "any",
      values: result.rows.map((row) => row[colIndex] ?? null),
    };
  });
  return columnarTable(n, columns);
}

function treeToColumnar(result: Tree) {
  const n = result.frames.length;
  const names: string[] = [];
  const keys: string[] = [];
  const parents = new Float64Array(n);
  const parentValid: boolean[] = [];
  let anyNullParent = false;
  const depths = new Float64Array(n);
  const selfs = new Float64Array(n);
  const inclusives = new Float64Array(n);
  const baselines = new Float64Array(n);
  const baselineValid: boolean[] = [];
  let anyBaseline = false;
  let anyNullBaseline = false;

  for (let i = 0; i < n; i++) {
    const f = result.frames[i];
    if (!f) continue;
    names.push(f.name);
    keys.push(f.key);
    if (f.parent === null) {
      parents[i] = 0;
      parentValid.push(false);
      anyNullParent = true;
    } else {
      parents[i] = f.parent;
      parentValid.push(true);
    }
    depths[i] = f.depth;
    selfs[i] = f.self;
    inclusives[i] = f.inclusive;
    if (f.baseline === undefined) {
      baselines[i] = 0;
      baselineValid.push(false);
      anyNullBaseline = true;
    } else {
      baselines[i] = f.baseline;
      baselineValid.push(true);
      anyBaseline = true;
    }
  }
  const columns: ColumnarColumn[] = [
    { name: "key", kind: "str", values: keys },
    { name: "name", kind: "str", values: names },
    anyNullParent
      ? { name: "parent", kind: "f64", values: parents, valid: parentValid }
      : { name: "parent", kind: "f64", values: parents },
    { name: "depth", kind: "f64", values: depths },
    { name: "self", kind: "f64", values: selfs },
    { name: "inclusive", kind: "f64", values: inclusives },
  ];
  if (anyBaseline) {
    columns.push(
      anyNullBaseline
        ? { name: "baseline", kind: "f64", values: baselines, valid: baselineValid }
        : { name: "baseline", kind: "f64", values: baselines },
    );
  }
  return columnarTable(n, columns);
}

export interface Prepared {
  plugin: Plugin;
  input: Record<string, unknown>;
  indices: number[];
  height: number;
  rowCount: number;
  paths: Record<string, string | null>;
  times: bigint[];
}

export function prepare(
  view: View,
  result: Result,
  width: number,
  offset: number,
  height: number,
): Prepared {
  const id = markOf(view);
  const settings = typeof view === "string" ? { mark: view } : view;
  const pkg = untrack(() => plugin(id));
  if (!pkg) throw new Error(`${id}: visualizer missing`);
  if (
    !positive(width) ||
    !positive(height) ||
    !Number.isFinite(offset) ||
    width > 32768 ||
    height > 32768
  ) {
    throw new Error(`${id}: invalid viewport`);
  }
  const { fromNs, toNs, resolution, truncated } = result;
  const range = { fromNs, toNs, resolution, truncated };

  if (pkg.kind === "custom") {
    const times: bigint[] = [];
    if (result.kind === "rows") {
      const table = rowsToColumnar(result, times);
      return {
        plugin: pkg,
        input: { rows: table, range },
        indices: Array.from({ length: result.rows.length }, (_, i) => i),
        height,
        rowCount: result.rows.length,
        paths: { rows: "rows" },
        times,
      };
    }
    const table = treeToColumnar(result);
    return {
      plugin: pkg,
      input: { frames: table, unit: result.unit, range },
      indices: Array.from({ length: result.frames.length }, (_, i) => i),
      height,
      rowCount: result.frames.length,
      paths: { frames: "frames" },
      times,
    };
  }

  const options = { ...pkg.options };
  let focus: string | undefined;
  for (const [key, value] of Object.entries(settings)) {
    if (["fields", "mark", "digest", "panelHeight"].includes(key)) continue;
    if (id === "traces" && key === "explorer") continue;
    if (key === "focus" && isFlame(pkg.projection) && typeof value === "string") {
      focus = value;
      continue;
    }
    if (!Object.hasOwn(options, key)) throw new Error(`${id}: unknown option ${key}`);
    if (!validOption(value, options[key])) throw new Error(`${id}: invalid option ${key}`);
    options[key] = value;
  }
  const { indices, total, ...slice } = project(
    pkg.projection,
    settings.fields ?? {},
    result,
    width,
    Math.max(0, offset),
    height,
    focus,
  );
  const input: Record<string, unknown> = {
    ...slice,
    rowCount: result.kind === "rows" ? result.rows.length : result.frames.length,
    height,
    projection: pkg.projection,
    options,
    range,
  };
  const times: bigint[] = [];
  collectTimes(input, times);
  const sliceRows = Array.isArray(slice.rows) ? slice.rows.length : 0;
  return {
    plugin: pkg,
    input,
    indices,
    height: total,
    rowCount: sliceRows,
    paths: { rows: "rows" },
    times,
  };
}
