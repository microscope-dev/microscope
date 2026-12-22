import type { TimeRange } from "../url";
import type { WindowNs } from "./drag";
import type { Zone } from "./zone";

const SECOND = 1000;
const MINUTE = 60 * SECOND;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
/** The longest range services answers. */
export const LONGEST = 366 * DAY;

export const DEFAULT_RANGE: TimeRange = { kind: "relative", seconds: 3600 };

export interface Preset {
  /** What to type for it. */
  key: string;
  range: TimeRange;
}

const last = (key: string, seconds: number): Preset => ({
  key,
  range: { kind: "relative", seconds },
});

export const PRESETS: readonly Preset[] = [
  last("5m", 300),
  last("15m", 900),
  last("30m", 1800),
  last("1h", 3600),
  last("6h", 21_600),
  last("24h", 86_400),
  last("7d", 604_800),
  last("30d", 2_592_000),
];

/** Whether a range ends now and moves with the clock. */
export const moving = (range: TimeRange): boolean => range.kind !== "absolute";

/** The whole milliseconds around an exact window. */
export function rangeAround({ from, to }: WindowNs): TimeRange {
  const startMs = Number(from / 1_000_000n);
  return {
    kind: "absolute",
    startMs,
    endMs: Math.max(startMs + 1, Number((to + 999_999n) / 1_000_000n)),
  };
}

/** Midnight at the start of the day `days` after the one `ms` is in. */
export function midnight(ms: number, zone: Zone, days = 0): number {
  const { year, month, day } = zone.parts(ms);
  return zone.at(year, month, day + days);
}

export function bounds(range: TimeRange, now: number, zone: Zone): { from: number; to: number } {
  switch (range.kind) {
    case "relative":
      return { from: now - range.seconds * SECOND, to: now };
    case "today":
      return { from: midnight(now, zone), to: now };
    case "absolute":
      return { from: range.startMs, to: range.endMs };
  }
}

/**
 * The range one length earlier or later, or null if there is none. Later than now is live again,
 * as is short of it by a tenth, since now moved on while someone looked at the past.
 */
export function step(
  range: TimeRange,
  direction: -1 | 1,
  now: number,
  zone: Zone,
): TimeRange | null {
  const { from, to } = bounds(range, now, zone);
  const length = to - from;
  if (direction < 0) {
    return length > 0 && from >= length
      ? { kind: "absolute", startMs: from - length, endMs: from }
      : null;
  }
  if (moving(range) || to > now) {
    return null;
  }
  return to + length < now - length / 10
    ? { kind: "absolute", startMs: to, endMs: to + length }
    : {
        kind: "relative",
        seconds: Math.min(LONGEST / SECOND, Math.max(1, Math.round(length / SECOND))),
      };
}

/** Twice the time around the same middle, or the next longer preset for one that ends now. */
export function widen(range: TimeRange, now: number, zone: Zone): TimeRange | null {
  const { from, to } = bounds(range, now, zone);
  const length = to - from;
  if (moving(range)) {
    return PRESETS.find((each) => now - bounds(each.range, now, zone).from > length)?.range ?? null;
  }
  if (length * 2 > LONGEST) {
    return null;
  }
  const startMs = Math.max(0, Math.floor(from - length / 2));
  const endMs = Math.max(to, Math.min(now, Math.ceil(to + length / 2)));
  return { kind: "absolute", startMs, endMs };
}

/**
 * How often to read a moving range again. A chart is a few hundred pixels wide, so reading
 * more often than a 360th of the range would not move it.
 */
export function cadence(range: TimeRange, now: number, zone: Zone): number | null {
  if (!moving(range)) {
    return null;
  }
  const { from, to } = bounds(range, now, zone);
  return Math.min(5 * MINUTE, Math.max(5 * SECOND, (to - from) / 360));
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const WEEKDAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const pad = (value: number, width = 2) => String(value).padStart(width, "0");

export const monthName = (month: number): string => MONTHS[month] ?? "";

/** Dec 21, with the year when it is not this one. */
export function dateText(ms: number, now: number, zone: Zone): string {
  const { year, month, day } = zone.parts(ms);
  return `${monthName(month)} ${day}${year === zone.parts(now).year ? "" : ` ${year}`}`;
}

/** 14:05, with seconds for ranges under five minutes and milliseconds for ones under five seconds. */
export function clockText(ms: number, length: number, zone: Zone): string {
  const { hour, minute, second, ms: fraction } = zone.parts(ms);
  const time = `${pad(hour)}:${pad(minute)}`;
  if (length >= 5 * MINUTE) {
    return time;
  }
  return `${time}:${pad(second)}${length < 5 * SECOND ? `.${pad(fraction, 3)}` : ""}`;
}

/** Whether a range is made of whole days. */
export const wholeDays = (from: number, to: number, zone: Zone): boolean =>
  from === midnight(from, zone) && to === midnight(to, zone);

const UNITS = [
  ["d", DAY],
  ["h", HOUR],
  ["m", MINUTE],
  ["s", SECOND],
  ["ms", 1],
] as const;

/** The two largest units of a length, such as 2h 30m. */
export function lengthText(length: number): string {
  let rest = length;
  const out: string[] = [];
  for (const [name, size] of UNITS) {
    const count = Math.floor(rest / size);
    if (count > 0 && out.length < 2) {
      out.push(`${count}${name}`);
    }
    rest -= count * size;
  }
  return out.join(" ");
}

function lastText(seconds: number): string {
  const units: [number, string, string][] = [
    [86_400, "day", "days"],
    [3600, "hour", "hours"],
    [60, "min", "min"],
    [1, "sec", "sec"],
  ];
  const [size, one, many] = units.find(([each]) => seconds % each === 0) ?? [1, "sec", "sec"];
  const count = seconds / size;
  if (count === 1 && size === 86_400) {
    return "Last 24 hours";
  }
  return count === 1 && size === 3600 ? "Last hour" : `Last ${count} ${count === 1 ? one : many}`;
}

export function rangeText(range: TimeRange, now: number, zone: Zone): string {
  if (range.kind === "relative") {
    return lastText(range.seconds);
  }
  if (range.kind === "today") {
    return "Today";
  }
  const { startMs: from, endMs: to } = range;
  const date = (ms: number) => dateText(ms, now, zone);
  const named = (ms: number) => {
    const start = midnight(ms, zone);
    if (start === midnight(now, zone)) {
      return "Today";
    }
    if (start === midnight(now, zone, -1)) {
      return "Yesterday";
    }
    return `${WEEKDAYS[zone.parts(ms).weekday]} ${date(ms)}`;
  };
  const oneDay = midnight(from, zone) === midnight(to - 1, zone);
  if (wholeDays(from, to, zone)) {
    return oneDay ? named(from) : `${date(from)} – ${date(to - 1)}`;
  }
  const time = (ms: number) => clockText(ms, to - from, zone);
  return midnight(from, zone) === midnight(to, zone)
    ? `${named(from)} ${time(from)} – ${time(to)}`
    : `${date(from)} ${time(from)} – ${date(to)} ${time(to)}`;
}
