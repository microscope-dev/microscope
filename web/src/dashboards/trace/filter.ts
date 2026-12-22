import type { Line, Log, Span, Trace } from "./model";

export interface Filters {
  /** Empty for every service. */
  services: ReadonlySet<string>;
  errors: boolean;
  critical: boolean;
  text: string;
}

export const NO_FILTERS: Filters = {
  services: new Set(),
  errors: false,
  critical: false,
  text: "",
};

const words = (filters: Filters) => filters.text.trim().toLowerCase();

export const filtering = (filters: Filters): boolean =>
  filters.services.size > 0 || filters.errors || filters.critical || words(filters) !== "";

export interface Match {
  spans: ReadonlySet<Span>;
  lines: ReadonlySet<Line>;
  /** The matching rows and every row above them. */
  kept: ReadonlySet<Line>;
  /** The runs that only match in part. */
  split: ReadonlySet<Line>;
}

const flat = (attrs: Readonly<Record<string, string>>) => Object.entries(attrs).flat();
const holds = (values: readonly string[], text: string) =>
  values.some((value) => value.toLowerCase().includes(text));

export const failed = (log: Log) => log.severity === "error" || log.severity === "fatal";

/** Whether a span passes the filters on services and on the critical path. */
function placed(trace: Trace, { services, critical }: Filters): (span: Span) => boolean {
  const waited = trace.path.reduce((sum, { from, to }) => sum + to - from, 0);
  return (span) =>
    (services.size === 0 || services.has(span.service)) &&
    // Less than a thousandth of the wait is not worth a row.
    (!critical || span.critical > waited / 1000);
}

function matchSpans(trace: Trace, logs: readonly Log[], filters: Filters): Set<Span> {
  const text = words(filters);
  const inPlace = placed(trace, filters);
  const logged = new Set(
    text ? logs.filter((log) => holds([log.body], text)).map((log) => log.span) : [],
  );
  const says = (span: Span) =>
    logged.has(span) ||
    holds([span.id, span.name, span.message, ...flat(span.attrs)], text) ||
    span.events.some((event) => holds([event.name, ...flat(event.attrs)], text));

  return new Set(
    trace.spans.filter(
      (span) => inPlace(span) && (!filters.errors || span.error) && (!text || says(span)),
    ),
  );
}

/** The spans that pass the filters and their rows, or null when nothing is filtered. */
export function match(trace: Trace, logs: readonly Log[], filters: Filters): Match | null {
  if (!filtering(filters)) return null;
  const spans = matchSpans(trace, logs, filters);
  const lines = new Set<Line>();
  const kept = new Set<Line>();
  for (const span of spans) {
    const own = trace.lineOf.get(span);
    if (own) lines.add(own);
    for (let line: Line | null = own ?? null; line && !kept.has(line); line = line.parent) {
      kept.add(line);
    }
  }

  // The path runs through a call even when all its time is spent further down.
  const through = filters.critical && !filtering({ ...filters, critical: false });
  const split = new Set<Line>();
  for (const run of trace.runs) {
    if (!kept.has(run)) continue;
    const matching = through ? kept : lines;
    if (run.children.some((line) => matching.has(line))) lines.add(run);
    if (!run.children.every((line) => matching.has(line))) split.add(run);
  }
  return { spans, lines, kept, split };
}

/** The logs that pass the filters. */
export function matchLogs(trace: Trace, logs: readonly Log[], filters: Filters): readonly Log[] {
  if (!filtering(filters)) return logs;
  const { services, critical, errors } = filters;
  const text = words(filters);
  const inPlace = placed(trace, filters);
  return logs.filter((log) => {
    const { span } = log;
    const here = span
      ? inPlace(span)
      : !critical && (services.size === 0 || services.has(log.service));
    return (
      here &&
      (!errors || failed(log) || span?.error === true) &&
      (!text || holds([log.body, ...flat(log.attrs)], text))
    );
  });
}

/** The runs to show as one row: all but those a filter splits or the selection is in. */
export function foldedRuns(trace: Trace, found: Match | null, selected: Line): Set<Line> {
  const folded = new Set<Line>(trace.runs.filter((run) => !found?.split.has(run)));
  for (let line = selected.parent; line; line = line.parent) folded.delete(line);
  return folded;
}

export interface Row {
  line: Line;
  depth: number;
  index: number;
}

/** The rows to list, from top to bottom. */
export function rowsOf(trace: Trace, found: Match | null, folded: ReadonlySet<Line>): Row[] {
  const rows: Row[] = [];
  const pending = trace.lines.map((line) => ({ line, depth: 0 })).toReversed();
  for (let next = pending.pop(); next; next = pending.pop()) {
    const { line, depth } = next;
    if (found && !found.kept.has(line)) continue;
    rows.push({ line, depth, index: rows.length });
    if (folded.has(line)) continue;
    for (const child of line.children.toReversed()) pending.push({ line: child, depth: depth + 1 });
  }
  return rows;
}
