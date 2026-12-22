import { createSignal } from "solid-js";

import type { Command } from "../ui/commands";

export interface Parts {
  year: number;
  /** From 0 for January, as Date counts. */
  month: number;
  day: number;
  hour: number;
  minute: number;
  second: number;
  ms: number;
  /** From 0 for Sunday. */
  weekday: number;
}

/** Calendar math in one time zone. `at` carries overflow, so day 0 is the last of the month before. */
export interface Zone {
  parts: (ms: number) => Parts;
  at: (
    year: number,
    month: number,
    day: number,
    hour?: number,
    minute?: number,
    second?: number,
  ) => number;
}

export const LOCAL: Zone = {
  parts: (ms) => {
    const date = new Date(ms);
    return {
      year: date.getFullYear(),
      month: date.getMonth(),
      day: date.getDate(),
      hour: date.getHours(),
      minute: date.getMinutes(),
      second: date.getSeconds(),
      ms: date.getMilliseconds(),
      weekday: date.getDay(),
    };
  },
  at: (year, month, day, hour = 0, minute = 0, second = 0) =>
    new Date(year, month, day, hour, minute, second).getTime(),
};

export const UTC: Zone = {
  parts: (ms) => {
    const date = new Date(ms);
    return {
      year: date.getUTCFullYear(),
      month: date.getUTCMonth(),
      day: date.getUTCDate(),
      hour: date.getUTCHours(),
      minute: date.getUTCMinutes(),
      second: date.getUTCSeconds(),
      ms: date.getUTCMilliseconds(),
      weekday: date.getUTCDay(),
    };
  },
  at: (year, month, day, hour = 0, minute = 0, second = 0) =>
    Date.UTC(year, month, day, hour, minute, second),
};

// Kept in this browser rather than the account, since local depends on where it is.
const KEY = "microscope-utc";

function cached(): boolean {
  try {
    return localStorage.getItem(KEY) === "true";
  } catch {
    // Storage can be disabled; times start out local.
    return false;
  }
}

const [utc, setSignal] = createSignal(cached());

/** Whether dashboards show times in UTC instead of the browser's zone. */
export { utc };

export function setUtc(next: boolean): void {
  try {
    localStorage.setItem(KEY, String(next));
  } catch {
    // Storage can be disabled; the choice lasts for this page only.
  }
  setSignal(next);
}

export const zone = (): Zone => (utc() ? UTC : LOCAL);

const short = new Intl.DateTimeFormat("en-US", { timeZoneName: "short" });

/** The browser zone's short name at an instant, such as EST or EDT. */
export const localName = (ms: number): string =>
  short.formatToParts(ms).find((part) => part.type === "timeZoneName")?.value ?? "Local";

const NS_PER_MS = 1_000_000n;

/** Minutes the chosen zone is ahead of UTC at an instant. */
const ahead = (ns: bigint): number =>
  utc() ? 0 : -new Date(Number(ns / NS_PER_MS)).getTimezoneOffset();

/** An instant's clock reading in the chosen zone, as if it were UTC, so ISO formatting shows it. */
const wall = (ns: bigint): bigint => ns + BigInt(Math.round(ahead(ns) * 60_000)) * NS_PER_MS;

/** The chosen zone's short name at an instant. */
export const zoneName = (ns: bigint): string => (utc() ? "UTC" : localName(Number(ns / NS_PER_MS)));

const iso = (ns: bigint): string => new Date(Number(wall(ns) / NS_PER_MS)).toISOString();

/** The first digits of 18:03:00.123 in the chosen zone. */
export const clock = (ns: bigint, digits = 8): string => iso(ns).slice(11, 11 + digits);

/** 2026-12-21 18:03:00.123 in the chosen zone. */
export const stamp = (ns: bigint): string => iso(ns).slice(0, 23).replace("T", " ");

const pad = (value: number) => String(value).padStart(2, "0");

/** ISO 8601 in the chosen zone with its offset, to the nanosecond. */
export function exact(ns: bigint): string {
  const tail = String(ns % NS_PER_MS)
    .padStart(6, "0")
    .replace(/0+$/u, "");
  const minutes = Math.round(ahead(ns));
  const size = Math.abs(minutes);
  const offset = utc()
    ? "Z"
    : `${minutes < 0 ? "-" : "+"}${pad(Math.floor(size / 60))}:${pad(size % 60)}`;
  return `${iso(ns).slice(0, -1)}${tail}${offset}`;
}

export const zoneCommand = (): Command => ({
  id: "time.zone",
  group: "Time",
  title: utc() ? "Show times in local time" : "Show times in UTC",
  keywords: "timezone",
  run: () => setUtc(!utc()),
});
