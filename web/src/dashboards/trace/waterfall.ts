import type { Rows } from "../model";
import { httpCode, outcome } from "../requests/span";

const limit = 2000;
const noParent = "0000000000000000";
export const spansSql = `SELECT ts, duration, name, service, status, span_id, parent_id, kind,
  status_message, ${httpCode}
  FROM spans ORDER BY ts LIMIT ${limit + 1}`;

export function logsSql(id: string) {
  if (!/^[a-f0-9]{16}$/u.test(id) || id === noParent) throw new Error("Missing span ID.");
  return `SELECT ts, severity, body FROM logs WHERE span_id = '${id}' ORDER BY ts LIMIT 201`;
}

function decode([
  ts,
  elapsed,
  name,
  service,
  status,
  id,
  parent,
  kind,
  message,
  http,
]: Rows["rows"][number]) {
  return {
    start: BigInt(String(ts)),
    duration: BigInt(String(elapsed)),
    name: String(name || "Unnamed span"),
    service: String(service ?? ""),
    status: String(status ?? ""),
    id: String(id ?? ""),
    parent: String(parent ?? ""),
    kind: String(kind ?? ""),
    message: String(message ?? ""),
    http: String(http ?? ""),
    error: outcome(status, http) === "error",
    depth: 0,
  };
}
export type Span = ReturnType<typeof decode>;

// SQL orders siblings by start time. Walk iteratively so even a deep or cyclic
// trace contributes each recorded row once.
export function waterfall(data: Rows) {
  const spans = data.rows.slice(0, limit).map((row) => decode(row));
  const first = spans[0];
  if (!first) return;
  const ids = new Map(spans.map((span) => [span.id, span]));
  const children = new Map<Span, Span[]>();
  const roots: Span[] = [];
  let end = first.start;
  for (const span of spans) {
    if (span.start + span.duration > end) end = span.start + span.duration;
    if (span.parent === noParent) roots.push(span);
    else {
      const parent = ids.get(span.parent);
      if (parent) {
        const group = children.get(parent) ?? [];
        group.push(span);
        children.set(parent, group);
      }
    }
  }
  const ordered: Span[] = [];
  const seen = new Set<Span>();
  function walk(root: Span) {
    const stack = [{ span: root, depth: 0 }];
    while (stack.length > 0) {
      const item = stack.pop();
      if (!item || seen.has(item.span)) continue;
      const { span, depth } = item;
      seen.add(span);
      ordered.push(span);
      span.depth = depth;
      for (const child of children.get(span)?.toReversed() ?? [])
        stack.push({ span: child, depth: depth + 1 });
    }
  }
  for (const span of roots) walk(span);
  const incomplete = roots.length !== 1 || seen.size !== spans.length || ids.size !== spans.length;
  for (const span of spans) if (!ids.has(span.parent)) walk(span);
  for (const span of spans) if (!seen.has(span)) walk(span);
  return {
    root: roots[0] ?? first,
    spans: ordered,
    start: first.start,
    duration: end - first.start,
    services: new Set(spans.map((span) => span.service).filter(Boolean)).size,
    error: spans.find((span) => span.error),
    incomplete,
    truncated: data.truncated || data.rows.length > limit,
  };
}
