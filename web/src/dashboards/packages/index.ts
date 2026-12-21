import { createSignal, untrack } from "solid-js";

import { isRecord } from "../../api";
import type { RendererCode } from "../../visualize/sandbox";
import { markOf, type Result, type View } from "../model";
import events from "./events.js?raw";
import budget from "./latency-budget.js?raw";
import profile from "./profile.js?raw";
import { isFlame, project, roles, type Projection } from "./project";
import series from "./series.js?raw";
import summary from "./summary.js?raw";

export type Option = number | boolean | string;
export interface Plugin {
  id: string;
  projection: Projection;
  options: Record<string, Option>;
  source: string;
  revision: number;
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

let revision = 0;
export function parsePlugin(source: string): Plugin {
  const header = /^\/\/ microscope:(.+)/u.exec(source)?.[1];
  if (!header) throw new Error("Expected // microscope: {…} on the first line");
  const manifest: unknown = JSON.parse(header);
  if (!isRecord(manifest)) throw new Error("Expected a manifest object");
  const { id, projection, options = {} } = manifest;
  if (typeof id !== "string" || !/^[\w-]+\/[\w-]+@\d+$/u.test(id))
    throw new Error("Expected an id like team/chart@1");
  if (typeof projection !== "string" || !Object.hasOwn(roles, projection))
    throw new Error(`${id}: unknown projection`);
  if (!isRecord(options)) throw new Error(`${id}: expected an options object`);
  const defaults: Record<string, Option> = {};
  for (const [key, value] of Object.entries(options)) {
    if (
      !key.trim() ||
      ["mark", "fields", "digest", "focus", "panelHeight"].includes(key) ||
      Object.hasOwn(Object.prototype, key)
    )
      throw new Error(`${id}: invalid option name ${key}`);
    if (!validOption(value))
      throw new Error(`${id}: ${key} must be a positive number, boolean or string`);
    defaults[key] = value;
  }
  return {
    id,
    projection: projection as Projection,
    options: defaults,
    source,
    revision: ++revision,
  };
}

// Keep the short IDs in existing dashboards. Downloaded copies already have distinct IDs.
export const bundled = new Map<string, Plugin>();
const sources: Record<Projection, string> = {
  line: series,
  bars: series,
  histogram: series,
  heatmap: series,
  latency: budget,
  logs: events,
  traces: events,
  timeline: events,
  waterfall: events,
  flame: profile,
  differential: profile,
  tree: profile,
  functions: profile,
  comparison: profile,
  stat: summary,
  table: summary,
  ranked: summary,
  breakdown: summary,
};
for (const projection of Object.keys(roles) as Projection[]) {
  const draw = sources[projection];
  const manifest = { id: `team/${projection}@1`, projection, options: {} };
  const source =
    projection === "latency"
      ? budget
      : `// microscope: ${JSON.stringify(manifest)}${draw.slice(draw.indexOf("\n"))}`;
  bundled.set(projection, parsePlugin(source));
}

const [plugins, publish] = createSignal<ReadonlyMap<string, Plugin>>(new Map());
export { plugins as customPlugins };
export const plugin = (id: string) => bundled.get(id) ?? plugins().get(id);
export const marks = () => [...bundled.keys(), ...plugins().keys()];

export interface PluginFile {
  name: string;
  source: string;
}

export function refresh(files: PluginFile[]) {
  const next = new Map<string, Plugin>();
  const seen = new Set<string>();
  const errors: string[] = [];
  const previous = untrack(plugins);
  for (const { name, source } of files) {
    try {
      const item = parsePlugin(source);
      if (seen.has(item.id)) {
        next.delete(item.id);
        throw new Error(`Duplicate visualizer ${item.id}`);
      }
      seen.add(item.id);
      const prior = previous.get(item.id);
      next.set(item.id, prior?.source === source ? prior : item);
    } catch (error) {
      errors.push(`${name}.js: ${String(error)}`);
    }
  }
  if (previous.size !== next.size || [...next].some(([id, item]) => previous.get(id) !== item))
    publish(next);
  return errors;
}

export function prepare(view: View, result: Result, width: number, offset: number, height: number) {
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
  const code: RendererCode = {
    name: id,
    digest: `dashboard:${pkg.revision}`,
    source: pkg.source,
  };
  const { indices, total, ...slice } = project(
    pkg.projection,
    settings.fields ?? {},
    result,
    width,
    Math.max(0, offset),
    height,
    focus,
  );
  const { fromNs, toNs, resolution, truncated } = result;
  const input = {
    ...slice,
    rowCount: result.kind === "rows" ? result.rows.length : result.frames.length,
    height,
    projection: pkg.projection,
    options,
    range: { fromNs, toNs, resolution, truncated },
  };
  if (JSON.stringify(input).length > 8 * 1024 * 1024) {
    throw new Error(
      `${id}: projected input exceeds 8 million characters; select fewer or shorter fields`,
    );
  }
  return { code, input, indices, height: total };
}
