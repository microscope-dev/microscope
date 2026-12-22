/**
 * Typed codecs for URL query parameters. Every filter, selection, and time range on a page goes
 * through one, so a copied URL restores the same view. A codec never throws: a value it cannot
 * read becomes its default, and its default is left out of the URL.
 */
export interface Codec<T> {
  readonly fallback: T;
  parse(raw: string): T | null;
  format(value: T): string;
  equal(a: T, b: T): boolean;
}

const same = <T>(a: T, b: T) => a === b;

export function text(fallback = ""): Codec<string> {
  return { fallback, parse: (raw) => raw, format: (value) => value, equal: same };
}

/** A whole number in [min, max]. */
export function int(fallback: number, min = 0, max = Number.MAX_SAFE_INTEGER): Codec<number> {
  return {
    fallback,
    parse: (raw) => {
      if (!/^-?\d+$/u.test(raw)) {
        return null;
      }
      const value = Number(raw);
      return Number.isSafeInteger(value) && value >= min && value <= max ? value : null;
    },
    format: String,
    equal: same,
  };
}

export function oneOf<const T extends string>(values: readonly T[], fallback: T): Codec<T> {
  return {
    fallback,
    parse: (raw) => values.find((value) => value === raw) ?? null,
    format: (value) => value,
    equal: same,
  };
}

export function flag(): Codec<boolean> {
  return {
    fallback: false,
    parse: (raw) => (raw === "1" ? true : raw === "0" ? false : null),
    format: (value) => (value ? "1" : "0"),
    equal: same,
  };
}

/** A time window: the last 15m, today so far, or absolute epoch milliseconds. */
export type TimeRange =
  | { kind: "relative"; seconds: number }
  | { kind: "today" }
  | { kind: "absolute"; startMs: number; endMs: number };

const UNITS = [
  ["d", 86_400],
  ["h", 3_600],
  ["m", 60],
  ["s", 1],
] as const;

export function timeRange(fallback: TimeRange): Codec<TimeRange> {
  return {
    fallback,
    parse: (raw) => {
      if (raw === "today") {
        return { kind: "today" };
      }
      const relative = /^(\d{1,9})([smhd])$/u.exec(raw);
      if (relative) {
        const unit = UNITS.find(([name]) => name === relative[2]);
        const seconds = Number(relative[1]) * (unit?.[1] ?? 1);
        return seconds > 0 ? { kind: "relative", seconds } : null;
      }
      const absolute = /^(\d{1,15})-(\d{1,15})$/u.exec(raw);
      if (absolute) {
        const startMs = Number(absolute[1]);
        const endMs = Number(absolute[2]);
        return startMs < endMs ? { kind: "absolute", startMs, endMs } : null;
      }
      return null;
    },
    format: (value) => {
      if (value.kind === "absolute") {
        return `${value.startMs}-${value.endMs}`;
      }
      if (value.kind === "today") {
        return value.kind;
      }
      // The largest unit that divides evenly keeps URLs short: 3600 seconds is 1h.
      const [name, size] = UNITS.find(([, each]) => value.seconds % each === 0) ?? ["s", 1];
      return `${value.seconds / size}${name}`;
    },
    equal: (a, b) => {
      switch (a.kind) {
        case "relative":
          return b.kind === a.kind && a.seconds === b.seconds;
        case "today":
          return b.kind === a.kind;
        case "absolute":
          return b.kind === a.kind && a.startMs === b.startMs && a.endMs === b.endMs;
      }
    },
  };
}

/** One dimension filter, such as env=prod. */
export interface Filter {
  key: string;
  value: string;
}

const escapePart = (part: string) => part.replaceAll(/[%,:]/gu, (char) => encodeURIComponent(char));

function unescapePart(part: string): string | null {
  try {
    return decodeURIComponent(part);
  } catch {
    return null;
  }
}

/**
 * Filters as key:value pairs joined by commas. Commas, colons, and percent signs inside a key
 * or value are percent-escaped so any text survives. Order is kept, since it is the order the
 * person added them.
 */
export function filters(): Codec<readonly Filter[]> {
  return {
    fallback: [],
    parse: (raw) => {
      if (raw === "") {
        return [];
      }
      const parsed: Filter[] = [];
      for (const pair of raw.split(",")) {
        const [rawKey, rawValue, extra] = pair.split(":");
        if (rawKey === undefined || rawValue === undefined || extra !== undefined) {
          return null;
        }
        const key = unescapePart(rawKey);
        const value = unescapePart(rawValue);
        if (!key || value === null) {
          return null;
        }
        parsed.push({ key, value });
      }
      return parsed;
    },
    format: (value) =>
      value.map((each) => `${escapePart(each.key)}:${escapePart(each.value)}`).join(","),
    equal: (a, b) =>
      a.length === b.length &&
      a.every((each, at) => each.key === b[at]?.key && each.value === b[at]?.value),
  };
}

// Codec's methods are bivariant in T, so any codec fits here.
type AnyCodec = Codec<unknown>;

export type Schema = Record<string, AnyCodec>;

export type Decoded<S> = { [K in keyof S]: S[K] extends Codec<infer T> ? T : never };

/** Reads every parameter in the schema from a query string, using defaults for bad values. */
export function decode<S extends Schema>(schema: S, search: string | URLSearchParams): Decoded<S> {
  const params = typeof search === "string" ? new URLSearchParams(search) : search;
  const out: Record<string, unknown> = {};
  for (const [name, codec] of Object.entries(schema) as [string, AnyCodec][]) {
    const raw = params.get(name);
    out[name] = raw === null ? codec.fallback : (codec.parse(raw) ?? codec.fallback);
  }
  return out as Decoded<S>;
}

/**
 * Writes the given values into a query string. Parameters at their default are removed, and
 * parameters outside the schema are kept, so pages can share one URL without erasing each
 * other's state.
 */
export function encode<S extends Schema>(
  schema: S,
  values: Partial<Decoded<S>>,
  current: string | URLSearchParams = "",
): string {
  const params = new URLSearchParams(current);
  for (const [name, value] of Object.entries(values)) {
    const codec = schema[name] as AnyCodec | undefined;
    if (!codec || value === undefined) {
      continue;
    }
    if (codec.equal(value, codec.fallback)) {
      params.delete(name);
    } else {
      params.set(name, codec.format(value));
    }
  }
  params.sort();
  const query = params.toString();
  return query === "" ? "" : `?${query}`;
}

/** Whether a path is a page itself or one under it. */
export const isUnder = (pathname: string, base: string): boolean =>
  pathname === base || pathname.startsWith(`${base}/`);
