import type { TimeRange } from "../url";
import { LONGEST, midnight, PRESETS, rangeText } from "./range";
import type { Zone } from "./zone";

const MINUTE = 60_000;
/** How much to show on each side of a single instant. */
const AROUND = 15 * MINUTE;

const UNITS = new Map(
  (
    [
      [1, "s sec secs second seconds"],
      [60, "m min mins minute minutes"],
      [3600, "h hr hrs hour hours"],
      [86_400, "d day days"],
      [604_800, "w wk wks week weeks"],
    ] as const
  ).flatMap(([seconds, names]) => names.split(" ").map((name) => [name, seconds] as const)),
);
const MONTH = "(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*";
const MONTHS = MONTH.slice(1, MONTH.indexOf(")")).split("|");
const WEEKDAYS = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/** A range someone asked for, or why there is none. */
export type Parsed = TimeRange | "future" | "unknown";

interface Point {
  ms: number;
  /** A date alone, which means the whole day. */
  wholeDay: boolean;
  /** A time alone, which the other end or today gives a date. */
  undated: boolean;
}

interface Options {
  /** The day a time alone is on, instead of today. */
  day?: number;
  /** Whether 2 can mean 2:00. */
  bareHours?: boolean;
  /** What a time with neither am nor pm takes. */
  half?: "a" | "p" | undefined;
}

const instant = (ms: number): Point => ({ ms, wholeDay: false, undated: false });

function iso(text: string, zone: Zone): Point | null {
  const found =
    /^(\d{4})-(\d\d)-(\d\d)(?:[t ](\d\d):(\d\d)(?::(\d\d)(?:[.,](\d{1,9}))?)?)? ?(z|utc|[+-]\d\d:?\d\d)?$/u.exec(
      text,
    );
  if (!found) {
    return null;
  }
  const [, year, month, day, hour, minute, second, fraction, offset] = found;
  const at = [Number(year), Number(month) - 1, Number(day)] as const;
  if (hour === undefined) {
    return { ms: zone.at(...at), wholeDay: true, undated: false };
  }
  const time = [Number(hour), Number(minute), Number(second ?? 0)] as const;
  const ms = Number((fraction ?? "").padEnd(3, "0").slice(0, 3));
  if (offset === undefined) {
    return instant(zone.at(...at, ...time) + ms);
  }
  const [, sign, hours, minutes] = /^([+-])(\d\d):?(\d\d)$/u.exec(offset) ?? [];
  const ahead = (sign === "-" ? -1 : 1) * (Number(hours ?? 0) * 60 + Number(minutes ?? 0));
  return instant(Date.UTC(...at, ...time) + ms - ahead * MINUTE);
}

/** Finds a date in the text. Without a year it is the latest one not in the future. */
function date(text: string, now: number, zone: Zone): { ms: number; rest: string } | null {
  const inYear = (month: number, day: number, year: string | undefined) => {
    const current = zone.parts(now).year;
    let ms = zone.at(year === undefined ? current : Number(year), month, day);
    if (year === undefined && ms > now) {
      ms = zone.at(current - 1, month, day);
    }
    return zone.parts(ms).month === month && day > 0 ? ms : null;
  };
  const forms: [RegExp, (found: RegExpExecArray) => number | null][] = [
    [/\btoday\b/u, () => midnight(now, zone)],
    [/\byesterday\b/u, () => midnight(now, zone, -1)],
    [
      new RegExp(`\\b${MONTH} (\\d{1,2})(?:st|nd|rd|th)?(?: (\\d{4}))?(?![\\d:])`, "u"),
      ([, month, day, year]) => inYear(MONTHS.indexOf(month ?? ""), Number(day), year),
    ],
    [
      new RegExp(`\\b(\\d{1,2})(?:st|nd|rd|th)? ${MONTH}(?: (\\d{4}))?(?![\\d:])`, "u"),
      ([, day, month, year]) => inYear(MONTHS.indexOf(month ?? ""), Number(day), year),
    ],
    [
      /\b(\d{1,2})\/(\d{1,2})(?:\/(\d{4}))?(?![\d/])/u,
      ([, month, day, year]) =>
        Number(month) <= 12 ? inYear(Number(month) - 1, Number(day), year) : null,
    ],
    [
      new RegExp(`\\b(?:last )?(${WEEKDAYS.join("|")})[a-z]*\\b`, "u"),
      ([, name]) => {
        const back = (zone.parts(now).weekday - WEEKDAYS.indexOf(name ?? "") + 7) % 7;
        return midnight(now, zone, -(back || 7));
      },
    ],
  ];
  for (const [form, read] of forms) {
    const found = form.exec(text);
    const ms = found && read(found);
    if (found && ms !== null) {
      const rest = `${text.slice(0, found.index)} ${text.slice(found.index + found[0].length)}`;
      return {
        ms,
        rest: rest
          .replace(/\bat\b/u, " ")
          .trim()
          .replaceAll(/\s+/gu, " "),
      };
    }
  }
  return null;
}

function point(raw: string, now: number, zone: Zone, options: Options = {}): Point | null {
  const text = raw.trim().replace(/^at /u, "").replaceAll(/\s+/gu, " ");
  if (text === "now") {
    return instant(now);
  }
  // Seconds, milliseconds, microseconds, or nanoseconds since the epoch.
  if (/^(?:\d{10}|\d{13}|\d{16}|\d{19})$/u.test(text)) {
    return instant(Number(text.padEnd(13, "0").slice(0, 13)));
  }
  const [, count, unit] = /^(\d+(?:\.\d+)?) ?([a-z]+) ago$/u.exec(text) ?? [];
  const seconds = UNITS.get(unit ?? "");
  if (count !== undefined && seconds !== undefined) {
    return instant(Math.round(now - Number(count) * seconds * 1000));
  }
  const written = iso(text, zone);
  if (written) {
    return written;
  }

  const day = date(text.replaceAll(",", " ").replaceAll(/\s+/gu, " "), now, zone);
  const time = (day?.rest ?? text).replace("noon", "12:00").replace("midnight", "0:00");
  if (day && time === "") {
    return { ms: day.ms, wholeDay: true, undated: false };
  }
  const found = /^(\d{1,2})(?::(\d\d))?(?::(\d\d))?(?:\.\d+)? ?(?:([ap])m?)?$/u.exec(time);
  if (!found) {
    return null;
  }
  const [, hours, minutes, secs, written12] = found;
  if (minutes === undefined && written12 === undefined && !options.bareHours) {
    return null;
  }
  let hour = Number(hours);
  const half = written12 ?? (hour >= 1 && hour <= 12 ? options.half : undefined);
  if (half !== undefined) {
    if (hour < 1 || hour > 12) {
      return null;
    }
    hour = (hour % 12) + (half === "p" ? 12 : 0);
  }
  if (hour > 23 || Number(minutes ?? 0) > 59 || Number(secs ?? 0) > 59) {
    return null;
  }
  const at = zone.parts(day?.ms ?? options.day ?? now);
  return {
    ms: zone.at(at.year, at.month, at.day, hour, Number(minutes ?? 0), Number(secs ?? 0)),
    wholeDay: false,
    undated: day === null,
  };
}

/** The same clock time some days later, whatever daylight saving does. */
function shiftDays(ms: number, days: number, zone: Zone): number {
  const { year, month, day, hour, minute, second } = zone.parts(ms);
  return zone.at(year, month, day + days, hour, minute, second);
}

function fixed(from: number, to: number, now: number): Parsed {
  if (from >= now) {
    return "future";
  }
  const range = { kind: "absolute", startMs: Math.max(0, from), endMs: Math.min(to, now) } as const;
  return range.endMs > range.startMs && range.endMs - range.startMs <= LONGEST ? range : "unknown";
}

function halfOf(text: string): "a" | "p" | undefined {
  const half = /\d ?([ap])m?$/u.exec(text.trim())?.[1];
  return half === "a" || half === "p" ? half : undefined;
}

/** Reads the two ends of a range, such as "2" and "3pm", or "dec 18" and "now". */
export function parseSpan(left: string, right: string, now: number, zone: Zone): Parsed {
  const [start, end] = [left.trim().toLowerCase(), right.trim().toLowerCase()];
  const length = /^(\d+(?:\.\d+)?) ?([a-z]+) ago$/u.exec(start);
  if (length && end === "now") {
    return parseTime(`${length[1]} ${length[2]}`, now, zone);
  }
  const read = (half?: "a" | "p") => {
    const from = point(start, now, zone, { bareHours: true, half });
    const to = from && point(end, now, zone, { bareHours: true, day: midnight(from.ms, zone) });
    return from && to ? { from, to } : null;
  };
  // In 2-3pm both ends are pm, and in 11-1pm only the second is.
  const half = halfOf(end);
  let found = read(half);
  if (half && found && found.to.undated && found.from.ms >= found.to.ms) {
    found = read(half === "a" ? "p" : "a");
  }
  if (!found) {
    return "unknown";
  }

  const { from, to } = found;
  let startMs = from.ms;
  let endMs = to.wholeDay ? midnight(to.ms, zone, 1) : to.ms;
  if (endMs <= startMs && to.undated && !from.wholeDay) {
    endMs = shiftDays(endMs, 1, zone);
  }
  if (from.undated && to.undated && startMs >= now) {
    startMs = shiftDays(startMs, -1, zone);
    endMs = shiftDays(endMs, -1, zone);
  }
  return startMs < endMs ? fixed(startMs, endMs, now) : "unknown";
}

/**
 * Reads a range typed in plain words: a length such as 90m, a day such as yesterday or Dec 18,
 * two times such as 2-3pm or 3h ago to 1h ago, or one instant, such as a timestamp from a log,
 * which gives the time around it.
 */
export function parseTime(raw: string, now: number, zone: Zone): Parsed {
  const text = raw
    .trim()
    .toLowerCase()
    .replaceAll(/\s+/gu, " ")
    .replace(/^from /u, "");
  if (text === "today") {
    return { kind: "today" };
  }
  if (text === "this week" || text === "last week") {
    const monday = midnight(now, zone, -((zone.parts(now).weekday + 6) % 7));
    return text === "this week"
      ? fixed(monday, now, now)
      : fixed(midnight(monday, zone, -7), monday, now);
  }
  const length = /^(last |past )?(\d+(?:\.\d+)?)? ?([a-z]+)$/u.exec(text);
  const unit = UNITS.get(length?.[3] ?? "");
  if (length && unit !== undefined && (length[1] ?? length[2]) !== undefined) {
    const seconds = Math.round(Number(length[2] ?? 1) * unit);
    return seconds > 0 && seconds * 1000 <= LONGEST ? { kind: "relative", seconds } : "unknown";
  }

  let ends = text.split(/ to | until | - | ?[–—] ?|\.\.+/u);
  if (ends.length === 1 && !/^\d{4}-\d\d/u.test(text)) {
    ends = text.split("-");
  }
  const [left, right] = ends;
  if (ends.length === 2 && left !== undefined && right !== undefined) {
    return parseSpan(left, right, now, zone);
  }

  const at = point(text, now, zone);
  if (!at) {
    return "unknown";
  }
  if (at.wholeDay) {
    return at.ms === midnight(now, zone)
      ? { kind: "today" }
      : fixed(at.ms, midnight(at.ms, zone, 1), now);
  }
  const ms = at.undated && at.ms > now ? shiftDays(at.ms, -1, zone) : at.ms;
  return ms > now ? "future" : fixed(ms - AROUND, ms + AROUND, now);
}

export interface Choice {
  label: string;
  /** What to type for it, or how long it is. */
  hint: string;
  range: TimeRange;
}

/** What to offer for typed text, best first, or every quick pick for none. */
export function choices(raw: string, now: number, zone: Zone): Choice[] {
  const choice = (range: TimeRange, hint = ""): Choice => ({
    label: rangeText(range, now, zone),
    hint,
    range,
  });
  const yesterday = parseTime("yesterday", now, zone);
  const picks = [
    ...PRESETS.map((preset) => choice(preset.range, preset.key)),
    choice({ kind: "today" }),
    ...(typeof yesterday === "string" ? [] : [choice(yesterday)]),
  ];
  const text = raw.trim().toLowerCase();
  if (text === "") {
    return picks;
  }

  const found: Choice[] = [];
  if (/^\d{1,3}$/u.test(text)) {
    // A bare number could be any unit.
    for (const unit of ["m", "h", "d"]) {
      const range = parseTime(text + unit, now, zone);
      if (typeof range !== "string") {
        found.push(choice(range, text + unit));
      }
    }
  } else {
    const range = parseTime(text, now, zone);
    if (typeof range !== "string") {
      found.push(choice(range));
    }
  }
  const matches = picks.filter(
    (pick) =>
      (pick.label.toLowerCase().includes(text) || pick.hint.startsWith(text)) &&
      !found.some((each) => each.label === pick.label),
  );
  return [...found, ...matches].slice(0, picks.length);
}
