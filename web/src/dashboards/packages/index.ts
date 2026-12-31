import { createSignal, untrack } from "solid-js";

import eventsSource from "../../../../views/visualizers-wasm/src/events.rs?raw";
import latencySource from "../../../../views/visualizers-wasm/src/latency_budget.rs?raw";
import profileSource from "../../../../views/visualizers-wasm/src/profile.rs?raw";
import seriesSource from "../../../../views/visualizers-wasm/src/series.rs?raw";
import summarySource from "../../../../views/visualizers-wasm/src/summary.rs?raw";
import visualizersUrl from "../../../generated/visualizers.wasm?url";
import {
  type Fit,
  type ProfileSummaryRow,
  rawVisualValue,
  type RawVisualValue,
  visualHost,
} from "../../visualize/host";
import { MAX_MODULE_BYTES, visualizerNames } from "../../visualize/protocol";
import type { VisualModule } from "../../visualize/sandbox";
import { type Column, markOf, type Result, type View } from "../model";

export type { Fit, ProfileSummaryRow };

export const rowHeight = 24;
export const levelHeight = 22;
export const maxFrames = 48_000;

export const roles = {
  table: [],
  stat: ["value"],
  line: ["time", "value"],
  bars: ["time", "value"],
  latency: ["time", "value"],
  ranked: ["label", "value"],
  breakdown: ["label", "value"],
  histogram: ["bucket", "count"],
  heatmap: ["time", "bucket", "count"],
  logs: ["time", "severity", "message", "service?", "trace?"],
  traces: ["time", "trace", "duration", "service?", "label?"],
  timeline: ["time", "duration", "label", "service?", "status?"],
  waterfall: ["time", "duration", "label", "span?", "parent?", "trace?", "service?", "status?"],
  flame: null,
  differential: null,
  tree: null,
  functions: null,
  comparison: null,
} as const;
export type Projection = keyof typeof roles;

export function isFlame(mark: Projection): boolean {
  return mark === "flame" || mark === "differential";
}

function scrollStep(mark: Projection): number {
  if (roles[mark] === null) return levelHeight;
  return ["logs", "table", "traces", "waterfall", "timeline", "ranked", "breakdown"].includes(mark)
    ? rowHeight
    : 0;
}

export function scrollBlock(mark: Projection, width: number, height: number): number {
  const step = scrollStep(mark);
  if (!step) return 0;
  const rows = isFlame(mark) ? Math.min(48, Math.floor(maxFrames / (3 * width))) : 48;
  return step * Math.max(Math.ceil(height / step), rows);
}

export function fit(mark: Projection, fields: Record<string, string>, columns: Column[]): Fit[] {
  return visualHost().fit(mark, fields, columns);
}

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

function loadBuiltinWasm(): Promise<{ digest: string; wasm: Uint8Array }> {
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

export interface Prepared {
  plugin: Plugin;
  input: RawVisualValue;
  indices: number[];
  height: number;
  rowCount: number;
  paths: Record<string, string | null>;
  times: bigint[];
  profileRows?: ProfileSummaryRow[];
}

export function prepare(
  view: View,
  result: Result,
  width: number,
  offset: number,
  height: number,
  viewportHeight?: number,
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

  if (pkg.kind === "custom") {
    const out = visualHost().prepare({
      mark: id,
      fields: {},
      result,
      width,
      offset: Math.max(0, offset),
      height,
      custom: true,
    });
    return {
      plugin: pkg,
      input: rawVisualValue(out.inputBytes),
      indices: out.indices,
      height: out.height,
      rowCount: out.rowCount,
      paths: result.kind === "rows" ? { rows: "rows" } : { frames: "frames" },
      times: out.times,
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

  const out = visualHost().prepare({
    mark: pkg.projection,
    fields: settings.fields ?? {},
    result,
    width,
    offset: Math.max(0, offset),
    height,
    ...(viewportHeight !== undefined && { viewportHeight }),
    ...(focus !== undefined && { focus }),
    options,
  });

  return {
    plugin: pkg,
    input: rawVisualValue(out.inputBytes),
    indices: out.indices,
    height: out.height,
    rowCount: out.rowCount,
    paths: { rows: "rows" },
    times: out.times,
    ...(out.profileRows !== undefined && { profileRows: out.profileRows }),
  };
}
