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

export const SERVER_REFRESH: Record<Refresh, string> = {
  off: "off",
  "5s": "s5",
  "15s": "s15",
  "30s": "s30",
  "1m": "m1",
  "5m": "m5",
  "15m": "m15",
};

/**
 * What a scope is compared against. A custom baseline's filters and window live in their own
 * parameters, base and baseRange, so they reuse the scope's codecs.
 */
export type Compare =
  | { kind: "none" }
  | { kind: "previous_version" }
  | { kind: "rest_of_group" }
  | { kind: "shift"; seconds: number }
  | { kind: "custom" };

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
      if (raw === "custom") {
        return { kind: "custom" };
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
            : value.kind === "custom"
              ? "custom"
              : "",
    equal: (a, b) =>
      a.kind === b.kind && (a.kind !== "shift" || (b.kind === "shift" && a.seconds === b.seconds)),
  };
}

/** A time range that may be absent; a custom baseline without one uses the scope's window. */
export function maybeRange(): Codec<TimeRange | null> {
  const inner = timeRange(shiftRange.fallback);
  return {
    fallback: null,
    parse: (raw) => inner.parse(raw),
    format: (value) => (value === null ? "" : inner.format(value)),
    equal: (a, b) => (a === null || b === null ? a === b : inner.equal(a, b)),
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
  /** A custom baseline's filters; none keeps the scope's own. */
  base: filters(),
  baseRange: maybeRange(),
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

function compareSpec(scope: Scope): Record<string, unknown> | null {
  const cmp = scope.cmp;
  switch (cmp.kind) {
    case "none": {
      return null;
    }
    case "shift": {
      return { kind: "shift", offset_secs: cmp.seconds };
    }
    case "custom": {
      return {
        kind: "custom",
        filters: dimensionFilters(scope.base),
        ...(scope.baseRange === null ? {} : { time_range: serverRange(scope.baseRange) }),
      };
    }
    default: {
      return { kind: cmp.kind };
    }
  }
}

/** The scope as the body services' query endpoints take under `scope`. */
export function viewScope(scope: Scope): Record<string, unknown> {
  const baseline = compareSpec(scope);
  return {
    ...(scope.org === 0 ? {} : { org_id: scope.org }),
    filters: dimensionFilters(scope.filter),
    time_range: serverRange(scope.range),
    refresh: SERVER_REFRESH[scope.refresh],
    ...(baseline === null ? {} : { compare: baseline }),
    ...(scope.fn === "" ? {} : { selection: { kind: "function", name: scope.fn } }),
  };
}
