import { isVisualHostLoaded, visualHost } from "../../visualize/host";
import type { Column, Rows, View } from "../model";
import { markOf } from "../model";
import { type Fit, fit, marks, plugin, type Projection, roles } from "../packages";
import { needs } from "./guide";

export const label = (id: string) =>
  id.includes("/") ? id : `${id[0]?.toUpperCase()}${id.slice(1)}`;

export const fields = (view: View) => (typeof view === "string" ? {} : (view.fields ?? {}));

function words(sql: string) {
  // A comment ends with its line, so there the layout matters.
  if (sql.includes("--")) return sql;
  return sql
    .split(/('(?:[^']|'')*')/u)
    .map((part, i) => (i % 2 ? part : part.replaceAll(/\s+/gu, " ").replaceAll(/ ?, ?/gu, ",")))
    .join("")
    .trim();
}

/** Whether a query's text means the same, however it is laid out. */
export const sameQuery = (a: string, b: string) => a === b || words(a) === words(b);

/** Charts for query results, or for CPU profiles. Custom Wasm visualizers accept either. */
export const chartsFor = (profile: boolean) =>
  marks().filter((id) => {
    const item = plugin(id);
    if (!item) return false;
    if (item.kind === "custom") return true;
    return (roles[item.projection] === null) === profile;
  });

/** What stops a column from filling a role. */
export function explain(check: Fit, columns: Column[], mapped?: string): string | undefined {
  const role = label(check.role);
  const column = check.column === undefined ? undefined : columns[check.column];
  switch (check.problem) {
    case "missing":
      return mapped
        ? `${role} uses ${mapped}, which this query does not return`
        : `${role} needs ${needs[check.role] ?? "a column"}`;
    case "ambiguous":
      return `Choose the ${check.role} column`;
    case "numeric":
      return `${role} needs a number, and ${column?.name} is ${column?.type}`;
    case "timestamp":
      return `${role} needs a timestamp, and ${column?.name} is ${column?.type}`;
    case "ms":
      return `${role} needs milliseconds, like quantile(0.95, duration) / 1000000 AS ms`;
    default:
      return undefined;
  }
}

/** Why a chart cannot draw these rows. Empty when it can. */
export function problems(view: View, result: Rows): string[] {
  if (!isVisualHostLoaded()) return [];
  const projection = plugin(markOf(view))?.projection;
  if (!projection || roles[projection] === null) return [];
  const mapped = fields(view);
  const found = fit(projection, mapped, result.columns).flatMap(
    (check) => explain(check, result.columns, mapped[check.role]) ?? [],
  );
  if (found.length > 0) return found;
  try {
    // Two rows are enough to catch a single-row chart like stat without drawing everything.
    visualHost().prepare({
      mark: projection,
      fields: mapped,
      result: { ...result, rows: result.rows.slice(0, 2) },
      width: 400,
      offset: 0,
      height: 200,
      cache: false,
    });
    return [];
  } catch (reason) {
    const text = reason instanceof Error ? reason.message : String(reason);
    return [label(text.replace(`${projection}: `, ""))];
  }
}

const required = (projection: Projection) =>
  (roles[projection] ?? []).filter((role) => !role.endsWith("?")).length;

/** The built-in chart that uses the most of these columns. */
export function best(result: Rows): string {
  let chosen: Projection = "table";
  for (const id of chartsFor(false)) {
    const projection = plugin(id)?.projection;
    if (projection !== id || problems(id, result).length > 0) continue;
    if (required(projection) > required(chosen)) chosen = projection;
  }
  return chosen;
}

/** Point a role at a column, or leave it unmapped when it would find that column anyway. */
export function mapField(view: View, role: string, name: string, columns: Column[]): View {
  const mark = markOf(view);
  const { [role]: _, ...rest } = fields(view);
  const projection = plugin(mark)?.projection;
  const automatic =
    projection && isVisualHostLoaded()
      ? fit(projection, rest, columns).find((check) => check.role === role)
      : undefined;
  const found = automatic && !automatic.problem && automatic.column !== undefined;
  if (name && !(found && columns[automatic.column ?? -1]?.name === name)) rest[role] = name;
  const { fields: __, ...settings } = typeof view === "string" ? { mark } : view;
  if (Object.keys(rest).length > 0) return { ...settings, fields: rest };
  return Object.keys(settings).length === 1 ? mark : settings;
}

/** Change the chart, keeping the columns the next one also uses. */
export function withMark(view: View, id: string): View {
  const item = plugin(id);
  if (!item) return view;
  if (item.kind === "custom") return id;
  const projection = item.projection;
  const allowed = new Set((roles[projection] ?? []).map((role) => role.replace(/\?$/u, "")));
  const kept = Object.entries(fields(view)).filter(([role]) => allowed.has(role));
  if (kept.length > 0) return { mark: id, fields: Object.fromEntries(kept) };
  return id;
}
