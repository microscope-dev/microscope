import { ApiError } from "../../api";
import { FleetClient } from "../../fleet/client";
import { EngineClient } from "../../profiler/engine/client";
import {
  type CallTree,
  decodeTree,
  EMPTY_TREE,
  type Summary,
  type TreeAnswer,
} from "../../profiler/model";
import { type Capture, type Input, openInEngine } from "../../profiler/source";
import { profileQuery, type Window } from "../../profiler/state";
import type { Frame, Tree } from "../model";
import { decodeRows, previousHour, type Scope, sqlRequest, windowFor } from "../sql";

export { ProfileDetails } from "./ProfileDetails";

export type ProfileScope = Scope & {
  host?: string;
  pid?: number;
  fn?: string;
  showAllFrames?: boolean;
};

interface Analysis {
  tree: CallTree;
  result: Tree;
  source:
    | { kind: "capture"; captures: Capture[]; range: Window | null; showAllFrames: boolean }
    | {
        kind: "fleet";
        machine: number | undefined;
        baseline: Scope["compare"];
        compare: (signal: AbortSignal) => Promise<CallTree>;
      };
}

function timestamp(value: string): bigint {
  if (!/^-?\d{1,19}$/u.test(value) || BigInt.asIntN(64, BigInt(value)) !== BigInt(value)) {
    throw new Error(`Invalid profile timestamp: ${value}`);
  }
  return BigInt(value);
}

async function hosted(
  client: FleetClient,
  scope: ProfileScope,
  signal: AbortSignal,
): Promise<Analysis> {
  const { org, project, service, environment, machine, host, pid, fn } = scope;
  const range = windowFor(scope);
  const toNs = range.toNs ?? `${Date.now()}000000`;
  const end = timestamp(toNs);
  const fromNs = range.fromNs ?? String(end - 3_600_000_000_000n);
  const start = timestamp(fromNs);
  if (start >= end) {
    throw new Error("The profile start must precede its end.");
  }
  const filters = [];
  if (service) filters.push({ dimension: "service.name", value: service });
  if (environment) filters.push({ dimension: "deployment.environment", value: environment });
  if (machine !== undefined) filters.push({ dimension: "host.id", value: String(machine) });
  if (host) filters.push({ dimension: "host.name", value: host });
  if (pid !== undefined) filters.push({ dimension: "process.pid", value: String(pid) });
  const request = {
    ...(org === 0 ? {} : { org_id: org }),
    project_ids: project === undefined ? [] : [project],
    ...(fn ? { selection: { kind: "function", name: fn } } : {}),
    filters,
    time_range: { kind: "absolute", start_time: start, end_time: end },
  };
  const load = async (compare: boolean, abort: AbortSignal) => {
    const query = compare ? { ...request, compare: scope.compare ?? previousHour } : request;
    const answer = await client.query(
      "flame",
      { scope: query, ...(scope.showAllFrames ? { show_all_frames: true } : {}) },
      abort,
    );
    if (answer.locked) throw new ApiError(403, "The selected project is no longer available.");
    if (compare && (answer.gaps.length > 0 || answer.truncated || answer.tree.baseTotal === null)) {
      throw new Error("No complete comparison is available for this window.");
    }
    return answer;
  };
  const answer = await load(Boolean(scope.compare), signal);
  return {
    source: {
      kind: "fleet",
      machine,
      baseline: scope.compare,
      compare: async (abort) => (await load(true, abort)).tree,
    },
    tree: answer.tree,
    result: {
      kind: "tree",
      frames: [],
      unit: answer.unit,
      fromNs,
      toNs,
      resolution: answer.coarse ? "coarse" : "samples",
      truncated: answer.truncated || answer.gaps.length > 0,
    },
  };
}

// A single process may report child spans for other services. Require a unique
// overlapping root service for its PID before showing service-scoped CPU.
async function matchesRun(
  summary: Summary,
  scope: Scope,
  from: bigint,
  to: bigint,
  signal: AbortSignal,
) {
  const pids = new Set(
    summary.threads.filter((thread) => thread.samples > 0).map((thread) => thread.pid),
  );
  const [pid] = pids;
  if (pids.size !== 1 || !pid || !Number.isSafeInteger(pid)) return false;
  const sql = `SELECT service, env FROM spans
    WHERE pid = ${pid} AND parent_id = '0000000000000000'
      AND ts < CAST(${to} AS TIMESTAMP) AND ts + duration > CAST(${from} AS TIMESTAMP)
    GROUP BY service, env LIMIT 2`;
  const { rows, truncated } = decodeRows(await sqlRequest(true, { org: 0 }, sql, signal), true);
  const [service, environment] = rows[0] ?? [];
  return (
    !truncated &&
    rows.length === 1 &&
    (!scope.service || scope.service === service) &&
    (!scope.environment || scope.environment === environment)
  );
}

async function local(
  captures: Capture[],
  scope: ProfileScope,
  signal: AbortSignal,
): Promise<Analysis> {
  const head = captures.at(-1);
  if (!head) throw new Error("No capture is open.");
  const base = captures.length === 2 ? captures[0] : null;
  if (base && base.summary.unit !== head.summary.unit) {
    throw new Error("Cannot compare captures with different weight units.");
  }
  const run = scope.runStartNs !== undefined;
  if (scope.machine !== undefined || (!run && (scope.service || scope.environment))) {
    throw new Error("A capture cannot filter by service, environment or machine.");
  }
  // run_local shifts perf samples to Unix time. The engine takes offsets from
  // the capture's own start, not the earlier instant when the run began.
  const startSetting = head.summary.settings?.find((setting) => setting.name === "start");
  const origin = run && startSetting ? timestamp(startSetting.value) : 0n;
  if (scope.runStartNs !== undefined && (!startSetting || origin < timestamp(scope.runStartNs))) {
    throw new Error("The capture clock does not match this run.");
  }
  const limit = origin + BigInt(head.summary.duration);
  const requestedStart = scope.fromNs === undefined ? origin : timestamp(scope.fromNs);
  const requestedEnd = scope.toNs === undefined ? limit : timestamp(scope.toNs);
  const start = requestedStart < origin ? origin : requestedStart;
  const end = requestedEnd > limit ? limit : requestedEnd;
  const result: Tree = {
    kind: "tree",
    frames: [],
    unit: head.summary.unit,
    resolution: "samples",
    truncated: captures.some((capture) => capture.file.truncated),
  };
  if (
    start >= end ||
    ((scope.service || scope.environment) &&
      !(await matchesRun(head.summary, scope, start, end, signal)))
  ) {
    return {
      source: {
        kind: "capture",
        captures,
        range: null,
        showAllFrames: Boolean(scope.showAllFrames),
      },
      tree: EMPTY_TREE,
      result,
    };
  }
  result.fromNs = String(start);
  result.toNs = String(end);
  let range: Window | null = null;
  if (scope.fromNs !== undefined || scope.toNs !== undefined) {
    range = { start: Number(start - origin), end: Number(end - origin) };
    if (!Number.isSafeInteger(range.start) || !Number.isSafeInteger(range.end)) {
      throw new TypeError("The capture window exceeds the engine's timestamp precision.");
    }
  }
  const params = profileQuery({
    profile: head.id,
    base: base?.id ?? null,
    granularity: "function",
    transforms: [],
    range,
    look: scope.showAllFrames ? "native" : "code",
  });
  const answer = await head.source.query<TreeAnswer>("profileTree", params);
  signal.throwIfAborted();
  return {
    source: {
      kind: "capture",
      captures,
      range,
      showAllFrames: Boolean(scope.showAllFrames),
    },
    tree: decodeTree(answer.value, answer.binary),
    result,
  };
}

export function createProfiles() {
  let engine: EngineClient | undefined;
  let fleet: FleetClient | undefined;
  let opening: Promise<Capture[]> | undefined;
  let analyses = new WeakMap<Frame, Analysis>();

  function dispose() {
    engine?.terminate();
    fleet?.terminate();
    engine = undefined;
    fleet = undefined;
    opening = undefined;
    analyses = new WeakMap();
  }

  function openServer(capture: Capture) {
    dispose();
    opening = Promise.resolve([capture]);
  }

  async function open(inputs: Input[]) {
    dispose();
    if (inputs.length === 0) return;
    if (inputs.length > 2) throw new Error("Open one capture or a pair to compare.");
    const current = analyses;
    engine = new EngineClient();
    opening = openInEngine(engine, inputs, 0, () => current === analyses);
    await opening;
  }

  async function read(scope: ProfileScope, signal: AbortSignal): Promise<Tree> {
    signal.throwIfAborted();
    const current = analyses;
    let analysis: Analysis;
    if (opening) {
      const captures = await opening;
      signal.throwIfAborted();
      if (current !== analyses) throw new DOMException("Source changed", "AbortError");
      analysis = await local(captures, scope, signal);
    } else {
      fleet ??= new FleetClient();
      analysis = await hosted(fleet, scope, signal);
    }
    signal.throwIfAborted();
    if (current !== analyses) throw new DOMException("Source changed", "AbortError");
    const { tree, result } = analysis;
    const ancestors: number[] = [];
    // Heaviest-first order changes on refresh. Identify the stack, not its row.
    const keys = tree.keys.map(({ name, kind, module, file, line }) =>
      JSON.stringify([name, kind, module, file, line]),
    );
    const bestFrameForKey = new Int32Array(tree.keys.length).fill(-1);
    const bestScoreForKey = new Float64Array(tree.keys.length).fill(-1);
    for (let i = 0; i < tree.count; i += 1) {
      const depth = tree.depth[i] ?? 0;
      if (depth > ancestors.length) throw new Error("Missing parent in profile tree.");
      ancestors.length = depth;
      const parent = ancestors.at(-1) ?? null;
      const key = tree.key[i] ?? 0;
      const frame: Frame = {
        key: (parent === null ? "" : (result.frames[parent]?.key ?? "")) + keys[key],
        name: tree.keys[key]?.name ?? "Unknown",
        parent,
        depth,
        self: tree.own[i] ?? 0,
        inclusive: tree.total[i] ?? 0,
      };
      if (tree.baseTotal) frame.baseline = tree.baseTotal[i] ?? 0;
      const score = tree.baseTotal ? Math.abs(frame.inclusive - (frame.baseline ?? 0)) : frame.self;
      if (score > (bestScoreForKey[key] ?? -1)) {
        bestScoreForKey[key] = score;
        bestFrameForKey[key] = i;
      }
      ancestors.push(i);
      result.frames.push(frame);
      current.set(frame, analysis);
    }
    if (tree.functions) {
      const { key: fnKey, own: fnOwn, total: fnTotal, baseTotal: fnBaseTotal } = tree.functions;
      result.functions = Array.from({ length: fnKey.length }, (_, i) => {
        const k = fnKey[i] ?? 0;
        const row = {
          index: bestFrameForKey[k] ?? -1,
          name: tree.keys[k]?.name ?? "Unknown",
          self: fnOwn[i] ?? 0,
          inclusive: fnTotal[i] ?? 0,
        };
        return fnBaseTotal ? { ...row, baseline: fnBaseTotal[i] ?? 0 } : row;
      });
    }
    return result;
  }

  return { open, openServer, read, dispose, analysis: (frame: Frame) => analyses.get(frame) };
}
