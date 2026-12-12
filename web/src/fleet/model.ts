/**
 * services' fleet query answers (services/src/server/query), checked and turned into typed
 * arrays. JSON and columnar answers become the same values, so panes never know which came.
 */
import { isRecord } from "../api";
import { bool, type Check, type Checked, list, nullable, num, record, str } from "../orgs/shape";
import { type CallTree, formatWeight, type ProfileKey } from "../profiler/model";
import type { TimeRange } from "../url";
import type { Column, Columnar } from "./columns";

export type QueryKind = "flame" | "over_time" | "by_machine" | "breakdown" | "dimensions";

export const QUERY_PATH: Record<QueryKind, string> = {
  flame: "/api/query/flame",
  over_time: "/api/query/over-time",
  by_machine: "/api/query/by-machine",
  breakdown: "/api/query/breakdown",
  dimensions: "/api/query/dimensions",
};

/** The answers services can send as columns; the rest are small and stay JSON. */
export const COLUMNAR: ReadonlySet<QueryKind> = new Set(["flame", "over_time", "by_machine"]);

export interface Gap {
  projectId: number;
  startTime: number;
  endTime: number;
  reason: string;
  kind: string;
}

interface Common {
  unit: string;
  locked: boolean;
  /** The newest sample in the answer, in epoch nanoseconds. */
  newestDataNs: number | null;
  /** Spans whose data was lost or is not readable yet. */
  gaps: Gap[];
}

export interface FleetFlame extends Common {
  tree: CallTree;
  samples: number;
  truncated: boolean;
  coarse: boolean;
}

export interface Series {
  label: string;
  display: string;
  values: Float64Array;
}

export interface Deploy {
  timeNs: number;
  version: string;
  display: string;
  service: string;
}

export interface FleetOverTime extends Common {
  /** Bucket starts in epoch milliseconds, which charts use. */
  timesMs: Float64Array;
  bucketNs: number;
  groupBy: string;
  series: Series[];
  compareSeries: Series[] | null;
  deploys: Deploy[];
}

export interface MachineRow {
  machineId: number;
  hostname: string;
  environment: string;
  overall: number;
  distanceFromMedian: number;
  values: Float64Array;
}

export interface FleetByMachine extends Common {
  timesMs: Float64Array;
  bucketNs: number;
  median: number;
  machines: MachineRow[];
}

const optionalNum: Check<number | undefined> = (value): value is number | undefined =>
  value === undefined || num(value);

const breakdownRow = record({
  value: str,
  total: num,
  share: num,
  baseTotal: optionalNum,
  delta: optionalNum,
  deltaPct: optionalNum,
});
export type BreakdownRow = Checked<typeof breakdownRow>;

export interface FleetBreakdown extends Common {
  dimension: string;
  total: number;
  baseTotal: number | null;
  rows: BreakdownRow[];
}

const stringLists = (value: unknown): value is Record<string, string[]> =>
  isRecord(value) && Object.values(value).every((each) => list(str)(each));
const strings = (value: unknown): value is Record<string, string> =>
  isRecord(value) && Object.values(value).every((each) => typeof each === "string");

const dimensions = record({
  orgId: num,
  locked: bool,
  projects: list(record({ id: num, name: str, permission: str })),
  machines: list(record({ id: num, hostname: str, environment: str, tags: strings })),
  indexed: stringLists,
  adhoc: stringLists,
  versions: strings,
});
export type FleetDimensions = Checked<typeof dimensions>;

function dimensionsOf(body: Record<string, unknown>): FleetDimensions {
  const { orgId, locked, projects, machines, indexed, adhoc, versions } = need(
    dimensions,
    body,
    "dimensions",
  );
  return { orgId, locked, projects, machines, indexed, adhoc, versions };
}

export interface Answers {
  flame: FleetFlame;
  over_time: FleetOverTime;
  by_machine: FleetByMachine;
  breakdown: FleetBreakdown;
  dimensions: FleetDimensions;
}

/** An answer's number arrays, wherever they came from. */
interface Numbers {
  floats(name: string): Float64Array | null;
  ints(name: string): Uint32Array | null;
  timesMs(name: string): Float64Array | null;
  /** Field `inner` of each of `count` items of list `outer`. */
  each(outer: string, inner: string, count: number): Float64Array[];
}

const NS_PER_MS = 1_000_000;

/** serde writes a NaN as null; it means no value, as a NaN does in a chart. */
function floats(raw: unknown, what: string): Float64Array {
  if (!Array.isArray(raw) || !raw.every((each) => each === null || num(each))) {
    throw new Error(`${what} is not a list of numbers`);
  }
  return Float64Array.from(raw as (number | null)[], (each) => each ?? Number.NaN);
}

function jsonNumbers(body: Record<string, unknown>): Numbers {
  return {
    floats: (name) => (body[name] === undefined ? null : floats(body[name], name)),
    ints: (name) => {
      const raw = body[name];
      if (raw === undefined) {
        return null;
      }
      if (
        !Array.isArray(raw) ||
        !raw.every((each) => Number.isInteger(each) && each >= 0 && each <= 0xff_ff_ff_ff)
      ) {
        throw new Error(`${name} is not a list of u32`);
      }
      return Uint32Array.from(raw as number[]);
    },
    timesMs: (name) => {
      const ns = body[name] === undefined ? null : floats(body[name], name);
      return ns && ns.map((each) => each / NS_PER_MS);
    },
    each: (outer, inner, count) => {
      const items = body[outer];
      if (!Array.isArray(items) || items.length !== count) {
        throw new Error(`${outer} is not a list`);
      }
      return items.map((item: unknown) =>
        floats(isRecord(item) ? item[inner] : undefined, `${outer}.${inner}`),
      );
    },
  };
}

function columnNumbers(answer: Columnar): Numbers {
  const typed = <T extends Column>(name: string, type: new (...args: never[]) => T) => {
    const column = answer.columns.get(name);
    if (column !== undefined && !(column instanceof type)) {
      throw new TypeError(`column ${name} has the wrong type`);
    }
    return (column as T | undefined) ?? null;
  };
  return {
    floats: (name) => typed(name, Float64Array),
    ints: (name) => typed(name, Uint32Array),
    timesMs: (name) => {
      const ns = typed(name, BigInt64Array);
      // Number() rounds the way JSON.parse does, so both paths give the same milliseconds.
      return ns && Float64Array.from(ns, (each) => Number(each) / NS_PER_MS);
    },
    each: (outer, inner, count) => {
      const joined = typed(`${outer}.${inner}`, Float64Array);
      if (count === 0) {
        return [];
      }
      if (joined === null || joined.length % count !== 0) {
        throw new Error(`column ${outer}.${inner} does not split into ${count} items`);
      }
      // Views, not copies: every item shares the answer's one buffer.
      const share = joined.length / count;
      return Array.from({ length: count }, (_, at) =>
        joined.subarray(at * share, (at + 1) * share),
      );
    },
  };
}

function need<T>(check: Check<T>, value: unknown, what: string): T {
  if (!check(value)) {
    throw new Error(`the answer's ${what} has an unexpected shape`);
  }
  return value;
}

const gap = record({ projectId: num, startTime: num, endTime: num, reason: str, kind: str });

function common(body: Record<string, unknown>): Common {
  return {
    unit: need(str, body.unit, "unit"),
    locked: need(bool, body.locked, "locked"),
    newestDataNs: need(nullable(num), body.newestDataNs ?? null, "newestDataNs"),
    gaps: need(list(gap), body.gaps ?? [], "gaps"),
  };
}

const keyShape = record({ name: str, kind: str });
const optional = <T>(value: T | undefined) => (value === undefined ? null : value);

function keysOf(raw: unknown): ProfileKey[] {
  return need(list(keyShape), raw, "keys").map((key) => {
    const extra = key as Record<string, unknown>;
    return {
      name: key.name,
      kind: key.kind,
      module: need(nullable(str), optional(extra.module), "key module"),
      file: need(nullable(str), optional(extra.file), "key file"),
      line: need(nullable(num), optional(extra.line), "key line"),
    };
  });
}

function flameOf(body: Record<string, unknown>, numbers: Numbers): FleetFlame {
  const count = need(num, body.nodes, "nodes");
  const keys = keysOf(body.keys);
  const column = <T extends { length: number }>(value: T | null, name: string): T => {
    if (value === null || value.length !== count) {
      throw new Error(`the flame's ${name} does not hold ${count} nodes`);
    }
    return value;
  };
  // A baseline is optional, but when it is there it covers every node.
  const maybe = (value: Float64Array | null, name: string) =>
    value === null ? null : column(value, name);
  const tree: CallTree = {
    count,
    own: column(numbers.floats("own"), "own"),
    total: column(numbers.floats("total"), "total"),
    key: column(numbers.ints("key"), "key"),
    depth: column(numbers.ints("depth"), "depth"),
    keys,
    weight: need(num, body.weight, "weight"),
    baseOwn: maybe(numbers.floats("baseOwn"), "baseOwn"),
    baseTotal: maybe(numbers.floats("baseTotal"), "baseTotal"),
    baseWeight: need(nullable(num), body.baseWeight ?? null, "baseWeight"),
  };
  for (const key of tree.key) {
    if (key >= keys.length) {
      throw new Error(`a flame node names key ${key} of ${keys.length}`);
    }
  }
  return {
    ...common(body),
    tree,
    samples: need(num, body.samples, "samples"),
    truncated: need(bool, body.truncated, "truncated"),
    coarse: need(bool, body.coarse, "coarse"),
  };
}

const seriesShape = list(record({ label: str, display: str }));
const deploy = record({ timeNs: num, version: str, display: str, service: str });

function timesOf(numbers: Numbers): Float64Array {
  const times = numbers.timesMs("timestampsNs");
  if (times === null) {
    throw new Error("the answer has no timestamps");
  }
  return times;
}

function seriesOf(body: Record<string, unknown>, numbers: Numbers, name: string, times: number) {
  const items = need(seriesShape, body[name], name);
  const values = numbers.each(name, "values", items.length);
  return items.map((item, at) => {
    const each = values[at] ?? new Float64Array(0);
    if (each.length !== times) {
      throw new Error(`series ${item.label} has ${each.length} values for ${times} times`);
    }
    return { label: item.label, display: item.display, values: each };
  });
}

function overTimeOf(body: Record<string, unknown>, numbers: Numbers): FleetOverTime {
  const timesMs = timesOf(numbers);
  return {
    ...common(body),
    timesMs,
    bucketNs: need(num, body.bucketNs, "bucketNs"),
    groupBy: need(str, body.groupBy, "groupBy"),
    series: seriesOf(body, numbers, "series", timesMs.length),
    compareSeries:
      body.compareSeries === undefined || body.compareSeries === null
        ? null
        : seriesOf(body, numbers, "compareSeries", timesMs.length),
    deploys: need(list(deploy), body.deploys, "deploys"),
  };
}

const machineShape = list(
  record({
    machineId: num,
    hostname: str,
    environment: str,
    overall: num,
    distanceFromMedian: num,
  }),
);

function byMachineOf(body: Record<string, unknown>, numbers: Numbers): FleetByMachine {
  const timesMs = timesOf(numbers);
  const machines = need(machineShape, body.machines, "machines");
  const values = numbers.each("machines", "values", machines.length);
  return {
    ...common(body),
    timesMs,
    bucketNs: need(num, body.bucketNs, "bucketNs"),
    median: need(num, body.median, "median"),
    machines: machines.map((machine, at) => {
      const each = values[at] ?? new Float64Array(0);
      if (each.length !== timesMs.length) {
        throw new Error(`machine ${machine.hostname} has the wrong number of values`);
      }
      const { machineId, hostname, environment, overall, distanceFromMedian } = machine;
      return { machineId, hostname, environment, overall, distanceFromMedian, values: each };
    }),
  };
}

function breakdownOf(body: Record<string, unknown>): FleetBreakdown {
  return {
    ...common(body),
    dimension: need(str, body.dimension, "dimension"),
    total: need(num, body.total, "total"),
    baseTotal: need(nullable(num), body.baseTotal ?? null, "baseTotal"),
    rows: need(list(breakdownRow), body.rows, "rows"),
  };
}

/**
 * Checks an answer and gives its typed form. The answer is either parsed JSON or a decoded
 * columnar answer. Throws on anything unexpected, so a bad answer never draws.
 */
export function answerOf<K extends QueryKind>(kind: K, answer: unknown): Answers[K] {
  const columnar = isRecord(answer) && answer.columns instanceof Map;
  const body = columnar ? (answer as unknown as Columnar).header : answer;
  if (!isRecord(body)) {
    throw new Error(`the ${kind} answer is not an object`);
  }
  const numbers = columnar ? columnNumbers(answer as unknown as Columnar) : jsonNumbers(body);
  const typed: { [Q in QueryKind]: () => Answers[Q] } = {
    flame: () => flameOf(body, numbers),
    over_time: () => overTimeOf(body, numbers),
    by_machine: () => byMachineOf(body, numbers),
    breakdown: () => breakdownOf(body),
    dimensions: () => dimensionsOf(body),
  };
  return typed[kind]();
}

/** The buffers an answer's typed arrays live in, to move them to the page without copying. */
export function buffersOf(value: unknown, into = new Set<ArrayBuffer>()): ArrayBuffer[] {
  if (ArrayBuffer.isView(value)) {
    into.add(value.buffer as ArrayBuffer);
  } else if (Array.isArray(value)) {
    for (const each of value) {
      buffersOf(each, into);
    }
  } else if (isRecord(value)) {
    for (const each of Object.values(value)) {
      buffersOf(each, into);
    }
  }
  return [...into];
}

/** Fleet values are often fractions of a core, which a whole-number format shows as 0. */
export function formatValue(value: number, unit: string): string {
  if (unit === "nanoseconds") {
    return formatWeight(value, unit);
  }
  const shown = Number(value.toPrecision(3));
  if (unit === "cores") {
    return `${shown} ${shown === 1 ? "core" : "cores"}`;
  }
  return unit === "percent" ? `${shown}%` : String(shown);
}

/**
 * A step series whose last bucket reaches its end. Without the closing point the last step has
 * no width, and a single bucket is an instant no chart can draw.
 */
export function closeSteps(
  timesMs: ArrayLike<number>,
  values: ArrayLike<number>,
  bucketNs: number,
): { xs: Float64Array; ys: Float64Array } {
  const count = timesMs.length;
  const xs = new Float64Array(count + (count > 0 ? 1 : 0));
  const ys = new Float64Array(xs.length);
  for (let at = 0; at < count; at += 1) {
    xs[at] = timesMs[at] ?? Number.NaN;
    ys[at] = values[at] ?? Number.NaN;
  }
  if (count > 0) {
    xs[count] = (timesMs[count - 1] ?? 0) + bucketNs / NS_PER_MS;
    ys[count] = values[count - 1] ?? Number.NaN;
  }
  return { xs, ys };
}

/** The highest value any machine reached, ignoring missing buckets. */
export function highest(machines: readonly { values: ArrayLike<number> }[]): number {
  let max = 0;
  for (const machine of machines) {
    for (let at = 0; at < machine.values.length; at += 1) {
      const value = machine.values[at] ?? 0;
      if (value > max) {
        max = value;
      }
    }
  }
  return max;
}

/**
 * Buckets folded into at most `columns` cells, each the highest of its buckets, so a short
 * spike still shows. A cell with no values is NaN.
 */
export function poolMax(values: ArrayLike<number>, columns: number): Float64Array {
  const count = Math.max(1, Math.min(values.length, Math.floor(columns)));
  const out = new Float64Array(count).fill(Number.NaN);
  for (let at = 0; at < values.length; at += 1) {
    const cell = Math.floor((at * count) / values.length);
    const value = values[at] ?? Number.NaN;
    const now = out[cell] ?? Number.NaN;
    if (Number.isFinite(value) && (Number.isNaN(now) || value > now)) {
      out[cell] = value;
    }
  }
  return out;
}

/**
 * The scope's window in epoch milliseconds. A relative one ends when services answered, or
 * now until it has.
 */
export function windowOf(range: TimeRange, answeredNs: number | null): { x0: number; x1: number } {
  if (range.kind === "absolute") {
    return { x0: range.startMs, x1: range.endMs };
  }
  const end = answeredNs === null ? Date.now() : answeredNs / NS_PER_MS;
  // Services reads at least one minute, even for shorter relative ranges.
  return { x0: end - Math.max(range.seconds, 60) * 1000, x1: end };
}
