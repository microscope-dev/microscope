const NS_PER_US = 1e3;
const NS_PER_MS = 1e6;
const NS_PER_S = 1e9;
const MINUTE_CUTOFF_NS = 59.95 * NS_PER_S;

export function isNanosecondUnit(unit: string): boolean {
  return unit === "ns" || unit === "nanoseconds";
}

/**
 * Formats a duration in nanoseconds as a concise human-readable string with units
 * (e.g. `42 ns`, `500 µs`, `12.3 ms`, `2.07 s`, `14m 45s`, `1h 30m`).
 */
export function formatDurationNs(ns: number | bigint): string {
  const n = Number(ns);
  if (!Number.isFinite(n) || n === 0) {
    return "0 ms";
  }
  const sign = n < 0 ? "-" : "";
  const abs = Math.abs(n);
  if (abs >= MINUTE_CUTOFF_NS) {
    const totalSeconds = Math.round(abs / NS_PER_S);
    const hours = Math.floor(totalSeconds / 3600);
    const minutes = Math.floor((totalSeconds % 3600) / 60);
    const seconds = totalSeconds % 60;
    if (hours > 0) {
      return minutes > 0 ? `${sign}${hours}h ${minutes}m` : `${sign}${hours}h`;
    }
    return seconds > 0 ? `${sign}${minutes}m ${seconds}s` : `${sign}${minutes}m`;
  }
  if (abs >= NS_PER_S) {
    return `${sign}${Number((abs / NS_PER_S).toPrecision(3))} s`;
  }
  if (abs >= NS_PER_MS) {
    return `${sign}${Number((abs / NS_PER_MS).toPrecision(3))} ms`;
  }
  if (abs >= NS_PER_US) {
    return `${sign}${Number((abs / NS_PER_US).toPrecision(3))} µs`;
  }
  return `${sign}${Math.round(abs)} ns`;
}

/** Formats a numeric weight or metric value using its unit (`nanoseconds`, `ms`, `s`, `bytes`, or counts). */
export function formatValue(value: number, unit = ""): string {
  if (!Number.isFinite(value)) {
    return "—";
  }
  if (isNanosecondUnit(unit)) {
    return formatDurationNs(value);
  }
  if (unit === "us" || unit === "µs" || unit === "microseconds") {
    return formatDurationNs(value * NS_PER_US);
  }
  if (unit === "ms" || unit === "milliseconds") {
    return formatDurationNs(value * NS_PER_MS);
  }
  if (unit === "s" || unit === "seconds") {
    return formatDurationNs(value * NS_PER_S);
  }
  const sign = value < 0 ? "-" : "";
  const abs = Math.abs(value);
  if (unit === "bytes" || unit === "B") {
    if (abs >= 2 ** 30) {
      return `${sign}${Number((abs / 2 ** 30).toPrecision(3))} GiB`;
    }
    if (abs >= 2 ** 20) {
      return `${sign}${Number((abs / 2 ** 20).toPrecision(3))} MiB`;
    }
    if (abs >= 1024) {
      return `${sign}${Number((abs / 1024).toPrecision(3))} KiB`;
    }
    return `${sign}${Math.round(abs)} B`;
  }
  const formatted =
    abs === 0 || Number.isInteger(value) || abs >= 1000
      ? Math.round(value).toLocaleString("en-US")
      : String(Number(value.toPrecision(3)));
  return unit && unit !== "samples" ? `${formatted} ${unit}` : formatted;
}

/** Formats a signed delta (`+2.07 s`, `-14m 45s`, `0 ms`). */
export function formatSignedValue(delta: number, unit = ""): string {
  if (!Number.isFinite(delta) || delta === 0) {
    return formatValue(0, unit);
  }
  return `${delta > 0 ? "+" : ""}${formatValue(delta, unit)}`;
}
