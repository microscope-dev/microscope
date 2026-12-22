import type { Attributes, Cell, Rows, SpanEvent } from "../model";
import { duration, outcome } from "../requests/span";

const SPANS = 5000;
const LOGS = 2000;
const NO_PARENT = "0".repeat(16);
const MS = 1e6;

export const spansSql = `SELECT ts, duration, name, service, host, pid, status, span_id, parent_id, kind,
  status_message, attrs, resource, events
  FROM spans ORDER BY ts, span_id LIMIT ${SPANS + 1}`;

export const logsSql = `SELECT ts, severity, body, service, span_id, attrs
  FROM logs ORDER BY ts LIMIT ${LOGS + 1}`;

/** Something recorded at one moment of a span. Times here count nanoseconds from the first span. */
export interface Happening {
  at: number;
  name: string;
  attrs: Attributes;
}

export interface Span {
  /** The span ID, made unique where a trace repeats one. */
  key: string;
  id: string;
  parent: string;
  name: string;
  service: string;
  /** The machine it ran on. */
  host: string;
  /** The process ID it reported, or 0. In a container that may be the container's own number. */
  pid: number;
  kind: string;
  message: string;
  http: string;
  error: boolean;
  start: number;
  end: number;
  duration: number;
  /** How much of the critical path is this span's own time. */
  critical: number;
  attrs: Attributes;
  resource: Attributes;
  events: Happening[];
  children: Span[];
}

export interface Service {
  name: string;
  spans: number;
  errors: number;
  /** The part of the critical path spent in this service, from 0 to 1. */
  share: number;
  color: string;
}

export interface Segment {
  from: number;
  to: number;
  span: Span;
}

export interface Log {
  at: number;
  severity: string;
  body: string;
  service: string;
  span: Span | undefined;
  attrs: Attributes;
}

interface Bar {
  id: string;
  name: string;
  service: string;
  start: number;
  end: number;
  duration: number;
  error: boolean;
  critical: boolean;
  parent: Line | null;
  children: Line[];
}

/** A row for one span. A call shares the row of the span that answered it. */
export interface SpanLine extends Bar {
  kind: "span";
  span: Span;
  caller: Span | null;
}

/** A row for the same call made many times in a row. */
export interface RunLine extends Bar {
  kind: "run";
  children: SpanLine[];
  sequential: boolean;
}

export type Line = SpanLine | RunLine;

export interface Trace {
  /** When the first span started, in nanoseconds since the epoch. */
  epoch: bigint;
  /** When the last span ended. */
  end: number;
  root: Span;
  spans: Span[];
  /** The errors nothing below them explains, in time order. */
  errors: Span[];
  services: Service[];
  path: Segment[];
  lines: Line[];
  lineOf: Map<Span, SpanLine>;
  runs: RunLine[];
  incomplete: boolean;
  truncated: boolean;
}

const string = (value: Cell | undefined) => String(value ?? "");
const attributes = (value: Cell | undefined) => (value ?? {}) as Attributes;

function readSpan(row: Rows["rows"][number], epoch: bigint): Span {
  const [ts, elapsed, name, service, host, pid, status, id, parent, kind, message] = row;
  const attrs = attributes(row[11]);
  const http = attrs["http.response.status_code"] ?? attrs["http.status_code"] ?? "";
  const start = Number(BigInt(string(ts)) - epoch);
  const length = Number(elapsed);
  return {
    key: string(id),
    id: string(id),
    parent: string(parent),
    name: string(name) || "Unnamed span",
    service: string(service) || "Unknown service",
    host: string(host),
    pid: Number(pid),
    kind: string(kind),
    message: string(message),
    http,
    error: outcome(status, http) === "error",
    start,
    end: start + length,
    duration: length,
    critical: 0,
    attrs,
    resource: attributes(row[12]),
    events: ((row[13] ?? []) as SpanEvent[]).map((event) => ({
      at: Number(BigInt(event.ts) - epoch),
      name: event.name,
      attrs: event.attrs,
    })),
    children: [],
  };
}

/** Links each span to its parent and returns the ones at the top. Cycles are cut. */
function grow(spans: readonly Span[]): Span[] {
  const byId = new Map<string, Span>();
  for (const [i, span] of spans.entries()) {
    if (byId.has(span.id)) span.key = `${span.id}-${i}`;
    else byId.set(span.id, span);
  }
  const roots: Span[] = [];
  for (const span of spans) {
    const parent = span.parent === NO_PARENT ? undefined : byId.get(span.parent);
    if (parent) parent.children.push(span);
    else roots.push(span);
  }
  const seen = new Set<Span>();
  function visit(root: Span) {
    const pending = [root];
    for (let span = pending.pop(); span; span = pending.pop()) {
      seen.add(span);
      // Only a cycle leads back to a span already seen.
      span.children = span.children.filter((child) => !seen.has(child));
      pending.push(...span.children);
    }
  }
  for (const root of roots) visit(root);
  for (const span of spans) {
    if (seen.has(span)) continue;
    roots.push(span);
    visit(span);
  }
  return roots.toSorted((a, b) => a.start - b.start);
}

/** Clocks round, so a child may seem to end just after the parent that waited for it. */
const ROUNDING = 0.05 * MS;

/**
 * What the request waited for, moment by moment. Going back from the end, a span waited for
 * whichever child finished last; the rest is its own time.
 */
function criticalPath(root: Span, top: readonly Span[]): Segment[] {
  const path: Segment[] = [];
  const pending: { span: Span; children: readonly Span[]; from: number; to: number }[] = [
    { span: root, children: top, from: root.start, to: root.end },
  ];
  for (let next = pending.pop(); next; next = pending.pop()) {
    const { span, children, from } = next;
    let at = next.to;
    for (const child of children.toSorted((a, b) => b.end - a.end)) {
      const start = Math.max(child.start, from);
      const end = Math.min(child.end, at);
      if (child.end > at + ROUNDING || end <= start) continue;
      if (at > end) path.push({ from: end, to: at, span });
      pending.push({ span: child, children: child.children, from: start, to: end });
      at = start;
    }
    if (at > from) path.push({ from, to: at, span });
  }
  return path.toSorted((a, b) => a.from - b.from);
}

/** The colors a service can have. The rest share one gray. */
const COLORS = 6;

function survey(spans: readonly Span[], errors: readonly Span[]): Service[] {
  const services = new Map<string, Service>();
  const find = (name: string) => {
    const service = services.get(name) ?? { name, spans: 0, errors: 0, share: 0, color: "" };
    services.set(name, service);
    return service;
  };
  const total = spans.reduce((sum, span) => sum + span.critical, 0) || 1;
  for (const span of spans) {
    const service = find(span.service);
    service.spans += 1;
    service.share += span.critical / total;
  }
  for (const span of errors) find(span.service).errors += 1;
  return [...services.values()]
    .toSorted((a, b) => b.share - a.share || b.spans - a.spans || a.name.localeCompare(b.name))
    .map((service, i) =>
      Object.assign(service, { color: `var(--service-${i < COLORS ? i + 1 : 0})` }),
    );
}

/** The span that answered a call, when the two agree on the result and nearly on the time. */
function answer(call: Span): Span | undefined {
  const [span, ...others] = call.children;
  if (!span || others.length > 0 || call.kind !== "client" || span.kind !== "server") return;
  const agree =
    call.error === span.error &&
    call.duration - span.duration <= Math.max(2 * MS, call.duration / 10) &&
    span.start >= call.start - MS / 2 &&
    span.end <= call.end + MS / 2;
  return agree ? span : undefined;
}

function spanLine(first: Span, parent: Line | null): SpanLine {
  const answered = answer(first);
  const span = answered ?? first;
  return {
    kind: "span",
    id: span.key,
    name: span.name,
    service: span.service,
    start: first.start,
    end: first.end,
    duration: first.duration,
    error: span.error,
    critical: first.critical > 0 || span.critical > 0,
    parent,
    children: [],
    span,
    caller: answered ? first : null,
  };
}

function runLine(lines: SpanLine[], first: SpanLine): RunLine {
  const { name, service, start, parent } = first;
  const end = Math.max(...lines.map((line) => line.end));
  const sequential = lines.every((line, i) => i === 0 || line.start >= (lines[i - 1]?.end ?? 0));
  const run: RunLine = {
    kind: "run",
    id: `run-${first.id}`,
    name,
    service,
    start,
    end,
    duration: sequential ? lines.reduce((sum, line) => sum + line.duration, 0) : end - start,
    error: lines.some((line) => line.error),
    critical: lines.some((line) => line.critical),
    parent,
    children: lines,
    sequential,
  };
  for (const line of lines) line.parent = run;
  return run;
}

const RUN = 5;

function fold(lines: readonly SpanLine[]): Line[] {
  const groups: SpanLine[][] = [];
  for (const line of lines) {
    const group = groups.at(-1);
    const last = group?.[0];
    if (group && last?.name === line.name && last.service === line.service) group.push(line);
    else groups.push([line]);
  }
  return groups.flatMap((group): Line[] => {
    const [first] = group;
    return first && group.length >= RUN ? [runLine(group, first)] : group;
  });
}

function draw(roots: readonly Span[]) {
  const lineOf = new Map<Span, SpanLine>();
  const runs: RunLine[] = [];
  const top: Line[] = [];
  const pending: { spans: readonly Span[]; parent: SpanLine | null }[] = [
    { spans: roots, parent: null },
  ];
  for (let next = pending.pop(); next; next = pending.pop()) {
    const { spans, parent } = next;
    const lines = spans.map((span) => spanLine(span, parent));
    for (const line of lines) {
      lineOf.set(line.span, line);
      if (line.caller) lineOf.set(line.caller, line);
      if (line.span.children.length > 0) pending.push({ spans: line.span.children, parent: line });
    }
    const folded = fold(lines);
    runs.push(...folded.filter((line) => line.kind === "run"));
    (parent?.children ?? top).push(...folded);
  }
  return { lines: top, lineOf, runs };
}

/** Reads the answer to `spansSql`. Returns nothing when the trace has no spans. */
export function readTrace(data: Rows): Trace | undefined {
  const [earliest] = data.rows;
  if (!earliest) return;
  const epoch = BigInt(string(earliest[0]));
  const spans = data.rows.slice(0, SPANS).map((row) => readSpan(row, epoch));
  const roots = grow(spans);
  const first = roots[0];
  if (!first) return;
  const end = spans.reduce((last, span) => Math.max(last, span.end), 0);

  // Until the first span arrives, the trace stands in for it, so its time still adds up.
  const recorded = roots.find((span) => span.parent === NO_PARENT);
  const root = recorded ?? first;
  const whole = recorded ?? { ...first, start: 0, end };
  const path = criticalPath(whole, recorded?.children ?? roots).filter(
    ({ span }) => span === recorded || span !== whole,
  );
  for (const { from, to, span } of path) span.critical += to - from;

  const errors = spans.filter((span) => span.error && !span.children.some((c) => c.error));
  return {
    epoch,
    end,
    root,
    spans,
    errors,
    services: survey(spans, errors),
    path,
    ...draw(roots),
    incomplete: !recorded || roots.length > 1,
    truncated: data.truncated || data.rows.length > SPANS,
  };
}

/** Reads the answer to `logsSql`. */
export function readLogs(data: Rows, trace: Trace): Log[] {
  const byId = new Map(trace.spans.map((span) => [span.key, span]));
  return data.rows.slice(0, LOGS).map(([ts, severity, body, service, span, attrs]) => ({
    at: Number(BigInt(string(ts)) - trace.epoch),
    severity: string(severity),
    body: string(body),
    service: string(service) || "Unknown service",
    span: byId.get(string(span)),
    attrs: attributes(attrs),
  }));
}

export const cutLogs = (data: Rows) => data.truncated || data.rows.length > LOGS;

/** The time a request took, or how much of it was recorded. */
export const requestTime = (trace: Trace) =>
  trace.root.parent === NO_PARENT ? trace.root.duration : trace.end;

/** The spans a row stands for. */
export const spansOf = ({ caller, span }: SpanLine): Span[] => (caller ? [caller, span] : [span]);

/**
 * What the times of a call and its answer say when they are too far apart to share a row. Two
 * machines' clocks can disagree, so a gap between them has to be larger to mean anything.
 */
export function gaps(call: Span): string[] {
  const [span, ...others] = call.children;
  if (!span || others.length > 0 || call.kind !== "client" || span.kind !== "server") return [];
  const together = call.host !== "" && call.host === span.host;
  const least = (together ? 2 : 10) * MS;
  const notes: string[] = [];

  if (span.start - call.start > least) {
    notes.push(`${duration(span.start - call.start)} before ${span.service} started`);
  }
  // A clock that runs ahead moves the end of the answer, but cannot make it take longer.
  if (span.end - call.end > least && (together || span.duration > call.duration)) {
    const late = duration(span.end - call.end);
    notes.push(`${span.service} kept going for ${late} after ${call.service} gave up`);
  } else if (call.end - span.end > least) {
    notes.push(`${duration(call.end - span.end)} after ${span.service} finished`);
  }
  return notes;
}
