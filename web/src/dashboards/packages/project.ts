import { decimate } from "../../charts/decimate";
import type { Cell, Column, Result, Rows } from "../model";
import { levelHeight, maxFrames, treeSlice } from "./tree";

export const rowHeight = 24;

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
  traces: ["time", "trace", "duration"],
  timeline: ["time", "duration", "label"],
  waterfall: ["time", "duration", "label", "span?", "parent?", "trace?", "service?", "status?"],
  flame: null,
  differential: null,
  tree: null,
  functions: null,
  comparison: null,
};
export type Projection = keyof typeof roles;

export function isFlame(mark: Projection) {
  return mark === "flame" || mark === "differential";
}

function scrollStep(mark: Projection) {
  if (roles[mark] === null) return levelHeight;
  return ["logs", "table", "traces", "waterfall", "timeline", "ranked", "breakdown"].includes(mark)
    ? rowHeight
    : 0;
}

// Keep a block on either side of the current one. A flame level can contain one frame per pixel.
export function scrollBlock(mark: Projection, width: number, height: number) {
  const step = scrollStep(mark);
  if (!step) return 0;
  const rows = isFlame(mark) ? Math.min(48, Math.floor(maxFrames / (3 * width))) : 48;
  return step * Math.max(Math.ceil(height / step), rows);
}

const aliases: Record<string, string[]> = {
  time: ["ts", "timestamp", "t", "ts_ns", "start_ns", "start"],
  message: ["body"],
  label: ["name", "thread", "function"],
  duration: ["duration_ns"],
  span: ["span_id"],
  parent: ["parent_id", "parent_span_id"],
  trace: ["trace_id"],
  bucket: ["upper", "bound", "le"],
  count: ["n"],
};
const numeric = new Set([
  "int",
  "float",
  "number",
  "duration",
  "integer",
  "double",
  "u64",
  "i64",
  "f64",
]);

export interface Fit {
  role: string;
  optional: boolean;
  /** The matched column. A role binds to it when there is no problem. */
  column?: number;
  problem?: "missing" | "ambiguous" | "numeric" | "timestamp";
}

/** Match each role of a mark to one result column, the way drawing it will. */
export function fit(mark: Projection, fields: Record<string, string>, columns: Column[]) {
  const bound: number[] = [];
  return (roles[mark] ?? []).map((spec): Fit => {
    const role = spec.replace(/\?$/u, "");
    const optional = role !== spec;
    const mapped = fields[role];
    const matches = columns.flatMap(({ name, type }, i) => {
      if (mapped !== undefined) return name === mapped ? [i] : [];
      if (role === "value") return numeric.has(type) && !bound.includes(i) ? [i] : [];
      if (
        name === role ||
        aliases[role]?.includes(name) ||
        (role === "time" && type === "timestamp") ||
        (role === "label" && (mark === "ranked" || mark === "breakdown") && type === "string")
      )
        return [i];
      return [];
    });
    const i = matches[0];
    const column = i === undefined ? undefined : columns[i];
    if (!column || i === undefined)
      return optional && mapped === undefined
        ? { role, optional }
        : { role, optional, problem: "missing" };
    if (matches.length !== 1) return { role, optional, problem: "ambiguous" };
    if (["value", "count", "duration", "bucket"].includes(role) && !numeric.has(column.type))
      return { role, optional, column: i, problem: "numeric" };
    if (role === "time" && column.type !== "timestamp" && !numeric.has(column.type))
      return { role, optional, column: i, problem: "timestamp" };
    bound.push(i);
    return { role, optional, column: i };
  });
}

function bind(
  mark: Projection,
  requested: string[],
  fields: Record<string, string>,
  columns: Column[],
) {
  const bindings = new Map<string, number>();
  const units: Record<string, string> = {};
  for (const role of Object.keys(fields)) {
    if (role.endsWith("?") || (!requested.includes(role) && !requested.includes(`${role}?`)))
      throw new Error(`${mark}: unknown field ${role}`);
  }
  for (const { role, column: i, problem } of fit(mark, fields, columns)) {
    const column = i === undefined ? undefined : columns[i];
    if (problem === "numeric")
      throw new Error(`${mark}: ${column?.name} must be numeric for ${role}`);
    if (problem === "timestamp") throw new Error(`${mark}: ${column?.name} must be a timestamp`);
    if (problem) throw new Error(`${mark}: ${problem} ${fields[role] ?? role}; map fields.${role}`);
    if (!column || i === undefined) continue;
    bindings.set(role, i);
    units[role] =
      column.unit ??
      (column.type === "duration" || column.type === "timestamp" || column.name.endsWith("_ns")
        ? "ns"
        : column.name === "ms"
          ? "ms"
          : "");
  }
  if (mark === "latency" && units.value !== "ms") throw new Error(`${mark}: value must be in ms`);
  return { bindings, units };
}

type Row = Record<string, Cell>;
function number(value: Cell | undefined, role: string) {
  if (
    (typeof value !== "number" && !(typeof value === "string" && value.trim())) ||
    !Number.isFinite(Number(value))
  )
    throw new Error(`Expected a finite ${role}`);
  return Number(value);
}

// Subtract the epoch before converting nanoseconds to floating point.
function difference(value: Cell | undefined, origin: Cell | undefined) {
  if (
    typeof value === "string" &&
    typeof origin === "string" &&
    /^-?\d+$/u.test(value) &&
    /^-?\d+$/u.test(origin)
  )
    return Number(BigInt(value) - BigInt(origin));
  return number(value, "time") - number(origin, "time");
}

const lines = new WeakMap<Rows, ReturnType<typeof series>>();

function series({ rows }: Rows, time: number, value: number) {
  const origin = rows[0]?.[time];
  const xs = new Float64Array(rows.length);
  const ys = new Float64Array(rows.length);
  let sorted = true;
  for (const [i, row] of rows.entries()) {
    const x = difference(row[time], origin);
    if (x < (xs[i - 1] ?? 0)) sorted = false;
    xs[i] = x;
    ys[i] = row[value] === null ? Number.NaN : number(row[value], "value");
  }
  if (sorted) return { time, value, xs, ys };
  const order = rows.map((_, i) => i);
  order.sort((a, b) => Number(xs[a]) - Number(xs[b]));
  const min = xs[order[0] ?? 0] ?? 0;
  return {
    time,
    value,
    order,
    xs: Float64Array.from(order, (i) => Number(xs[i]) - min),
    ys: Float64Array.from(order, (i) => Number(ys[i])),
  };
}

function nest(rows: Row[]) {
  const id = (r: Row, key: string) => `${r.trace ?? ""}/${r[key]}`;
  const spans = new Map(rows.map((r, i) => [id(r, "span"), i]));
  if (spans.size !== rows.length) throw new Error("waterfall: duplicate span IDs");
  const children = new Map<number, number[]>();
  const roots: number[] = [];
  for (const [i, r] of rows.entries()) {
    const parent = spans.get(id(r, "parent"));
    if (parent === undefined) {
      roots.push(i);
      r.orphan = Boolean(r.parent && !/^0+$/u.test(String(r.parent)));
    } else {
      const list = children.get(parent) ?? [];
      list.push(i);
      children.set(parent, list);
    }
  }
  const order: number[] = [];
  const stack = roots.toReversed().map((i) => ({ i, depth: 0 }));
  while (stack.length > 0) {
    const item = stack.pop();
    if (!item) break;
    const r = rows[item.i];
    if (r) r.depth = item.depth;
    order.push(item.i);
    for (const i of children.get(item.i)?.toReversed() ?? [])
      stack.push({ i, depth: item.depth + 1 });
  }
  if (order.length !== rows.length) throw new Error("waterfall: cyclic span parents");
  return order;
}

function windowRows(result: Rows, indices: number[], bindings: Map<string, number>) {
  return indices.map((i) => {
    const values = result.rows[i] ?? [];
    const row: Row = {};
    for (const [role, column] of bindings) {
      const value = values[column] ?? null;
      row[role] =
        value !== null && ["value", "duration", "bucket", "count"].includes(role)
          ? number(value, role)
          : value;
      if (role === "bucket" && value === null) throw new Error("Missing bucket boundary");
      if ((role === "duration" || role === "count") && Number(value) < 0)
        throw new Error(`Negative ${role}`);
    }
    return row;
  });
}

export function project(
  mark: Projection,
  fields: Record<string, string>,
  result: Result,
  width: number,
  offset: number,
  height: number,
  focus?: string,
) {
  const requested = roles[mark];
  if (requested === null) {
    if (result.kind !== "tree" || Object.keys(fields).length > 0)
      throw new Error(`${mark}: requires a profile tree without field mappings`);
    return treeSlice(mark, result, width, offset, height, focus);
  }
  if (result.kind !== "rows") throw new Error(`${mark}: requires SQL rows`);
  const { bindings, units } = bind(mark, requested, fields, result.columns);
  const step = rowHeight;
  const scroll = scrollStep(mark) !== 0;
  const total = scroll ? result.rows.length * step : height;
  const first = scroll ? Math.floor(offset / step) : 0;
  const end = scroll ? Math.ceil((offset + height) / step) : result.rows.length;
  const top = scroll ? first * step - offset : 0;
  const columns = mark === "table" ? result.columns.map((c) => c.name) : [];
  if (["logs", "table", "traces"].includes(mark)) {
    const indices = result.rows.slice(first, end).map((_, i) => first + i);
    if (mark === "table") {
      const rows = indices.map((i) => ({ cells: result.rows[i] }));
      return { indices, rows, columns, units, top, step, total };
    }
    const rows = windowRows(result, indices, bindings);
    if (mark === "logs") {
      for (const row of rows) {
        const id = String(row.trace);
        row.link = /^[a-f\d]{32}$/iu.test(id) && !/^0+$/u.test(id) ? id.slice(-6) : null;
        delete row.trace;
      }
    }
    return {
      indices,
      rows,
      columns,
      units,
      top,
      step,
      total,
    };
  }
  if (mark === "stat" && result.rows.length > 1) throw new Error("stat: aggregate to one row");
  if (mark === "line") {
    const time = bindings.get("time");
    const value = bindings.get("value");
    if (time === undefined || value === undefined) throw new Error("Missing line fields");
    let line = lines.get(result);
    if (!line || line.time !== time || line.value !== value) {
      line = series(result, time, value);
      lines.set(result, line);
    }
    const { xs, ys, order } = line;
    const extent = xs.at(-1) ?? 0;
    const points = decimate(xs, ys, 0, extent || 1, width);
    if (points.length > 32000)
      throw new Error("line: too many marks; narrow the range or group the query");
    const kept = points.indices.subarray(0, points.length);
    const indices = Array.from(kept, (i) => order?.[i] ?? i);
    const rows = windowRows(result, indices, bindings);
    for (const [i, row] of rows.entries()) row.x = xs[kept[i] ?? 0] ?? 0;
    return { indices, rows, units, top, step, total, extent };
  }
  const { order, rows, extent } = layout(mark, result, bindings, units, scroll);
  const indices = scroll ? order.slice(first, end) : order;
  if (indices.length > 32000)
    throw new Error(`${mark}: too many marks; narrow the range or group the query`);
  const visible = indices.map((i) => {
    const row = rows[i];
    if (!row) throw new Error(`${mark}: missing projected row`);
    if (mark !== "waterfall") return row;
    // Span identifiers are only needed to derive the hierarchy, not to draw it.
    const { time, duration, label, x, depth, orphan, service, status } = row;
    return { time, duration, label, x, depth, orphan, service, status };
  });
  return { indices, rows: visible, units, top, step, total, extent };
}

// A snapshot can back several panels with different column mappings.
type Layout = { order: number[]; rows: Row[]; extent: number };
const layouts = new WeakMap<Rows, Map<string, Layout>>();

function layout(
  mark: Projection,
  result: Rows,
  bindings: Map<string, number>,
  units: Record<string, string>,
  scroll: boolean,
) {
  const key = JSON.stringify([mark, ...bindings]);
  const cache = layouts.get(result) ?? new Map<string, Layout>();
  const cached = cache.get(key);
  if (cached) return cached;
  let indices = result.rows.map((_, i) => i);
  const rows = windowRows(result, indices, bindings);
  let extent = 0;
  if (bindings.has("time")) {
    const origin = rows[0]?.time;
    let min = 0;
    for (const r of rows) {
      r.x = difference(r.time, origin);
      min = Math.min(min, r.x);
    }
    for (const r of rows) {
      r.x = Number(r.x) - min;
      extent = Math.max(extent, r.x + (scroll ? number(r.duration, "duration") : 0));
    }
    if (scroll && units.duration && units.time && units.duration !== units.time)
      throw new Error(`${mark}: duration and time need matching units`);
    if (mark === "waterfall" && bindings.has("span")) indices = nest(rows);
    if (!scroll) {
      indices.sort((a, b) => Number(rows[a]?.x) - Number(rows[b]?.x));
    }
  } else if (scroll) {
    indices.sort(
      (a, b) => Number(rows[b]?.value ?? -Infinity) - Number(rows[a]?.value ?? -Infinity),
    );
    for (const row of rows) extent = Math.max(extent, Math.abs(Number(row.value)));
  } else if (mark === "histogram")
    indices.sort((a, b) => Number(rows[a]?.bucket) - Number(rows[b]?.bucket));
  const resultLayout = { order: indices, rows, extent };
  cache.set(key, resultLayout);
  layouts.set(result, cache);
  return resultLayout;
}
