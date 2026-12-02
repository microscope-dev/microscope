/**
 * A fleet workspace's scope as URL state, and its form as services' ViewScope
 * (services/src/server/query/scope.rs). Everything a person slices by lives in the URL, so a
 * copied link and Back both restore the exact scope.
 */
import {
  type Codec,
  type Decoded,
  type Filter,
  filters,
  int,
  oneOf,
  text,
  type TimeRange,
  timeRange,
} from "../url";

export const REFRESH = ["off", "5s", "15s", "30s", "1m", "5m", "15m"] as const;
export type Refresh = (typeof REFRESH)[number];

const SERVER_REFRESH: Record<Refresh, string> = {
  off: "off",
  "5s": "s5",
  "15s": "s15",
  "30s": "s30",
  "1m": "m1",
  "5m": "m5",
  "15m": "m15",
};

/** What a scope is compared against. Services also takes a custom baseline; no picker offers it yet. */
export type Compare =
  | { kind: "none" }
  | { kind: "previous_version" }
  | { kind: "rest_of_group" }
  | { kind: "shift"; seconds: number };

const shiftRange = timeRange({ kind: "relative", seconds: 3_600 });

/** Services accepts shifts from a minute to 366 days. */
const MOST_SHIFT = 366 * 86_400;

export function compare(): Codec<Compare> {
  return {
    fallback: { kind: "none" },
    parse: (raw) => {
      if (raw === "prev") {
        return { kind: "previous_version" };
      }
      if (raw === "rest") {
        return { kind: "rest_of_group" };
      }
      const shift = raw.startsWith("shift-") ? shiftRange.parse(raw.slice(6)) : null;
      return shift?.kind === "relative" && shift.seconds >= 60 && shift.seconds <= MOST_SHIFT
        ? { kind: "shift", seconds: shift.seconds }
        : null;
    },
    format: (value) =>
      value.kind === "previous_version"
        ? "prev"
        : value.kind === "rest_of_group"
          ? "rest"
          : value.kind === "shift"
            ? `shift-${shiftRange.format({ kind: "relative", seconds: value.seconds })}`
            : "",
    equal: (a, b) =>
      a.kind === b.kind && (a.kind !== "shift" || (b.kind === "shift" && a.seconds === b.seconds)),
  };
}

export const SCOPE = {
  /** The org whose fleet this is; 0 is your personal one. */
  org: int(0),
  range: timeRange({ kind: "relative", seconds: 3_600 }),
  filter: filters(),
  /** The fn: stack filter: only stacks through this function. */
  fn: text(""),
  cmp: compare(),
  refresh: oneOf(REFRESH, "1m"),
};

export type Scope = Decoded<typeof SCOPE>;

/** Services' shortest relative window. */
export const LEAST_SECONDS = 60;

const NS_PER_MS = 1_000_000;

function serverRange(range: TimeRange) {
  return range.kind === "relative"
    ? { kind: "relative", duration_secs: Math.max(range.seconds, LEAST_SECONDS) }
    : {
        kind: "absolute",
        start_time: range.startMs * NS_PER_MS,
        end_time: range.endMs * NS_PER_MS,
      };
}

const dimensionFilters = (list: readonly Filter[]) =>
  list.map((each) => ({ dimension: each.key, value: each.value }));

/** The scope as the body services' query endpoints take under `scope`. */
export function viewScope(scope: Scope): Record<string, unknown> {
  const cmp = scope.cmp;
  return {
    ...(scope.org === 0 ? {} : { org_id: scope.org }),
    filters: dimensionFilters(scope.filter),
    time_range: serverRange(scope.range),
    refresh: SERVER_REFRESH[scope.refresh],
    ...(cmp.kind === "none"
      ? {}
      : {
          compare:
            cmp.kind === "shift" ? { kind: "shift", offset_secs: cmp.seconds } : { kind: cmp.kind },
        }),
    ...(scope.fn === "" ? {} : { selection: { kind: "function", name: scope.fn } }),
  };
}
