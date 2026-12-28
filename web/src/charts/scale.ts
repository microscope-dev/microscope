/** Axis math shared by charts: nice ticks for UTC time and short number labels. */

/** A step of 1, 2, or 5 times a power of ten that gives about `target` ticks over the span. */
function niceStep(span: number, target: number): number {
  const raw = span / Math.max(1, target);
  const magnitude = 10 ** Math.floor(Math.log10(raw));
  const norm = raw / magnitude;
  const factor = norm <= 1 ? 1 : norm <= 2 ? 2 : norm <= 5 ? 5 : 10;
  return factor * magnitude;
}

const SECOND = 1000;
const MINUTE = 60 * SECOND;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

const TIME_STEPS = [
  1,
  2,
  5,
  10,
  20,
  50,
  100,
  200,
  500,
  SECOND,
  2 * SECOND,
  5 * SECOND,
  10 * SECOND,
  15 * SECOND,
  30 * SECOND,
  MINUTE,
  2 * MINUTE,
  5 * MINUTE,
  10 * MINUTE,
  15 * MINUTE,
  30 * MINUTE,
  HOUR,
  2 * HOUR,
  3 * HOUR,
  6 * HOUR,
  12 * HOUR,
  DAY,
  2 * DAY,
  7 * DAY,
  14 * DAY,
  30 * DAY,
];

/** The smallest clock-friendly step (1s, 15m, 6h, ...) giving at most about `target` ticks. */
export function timeStep(span: number, target: number): number {
  const raw = span / Math.max(1, target);
  return TIME_STEPS.find((step) => step >= raw) ?? niceStep(span, target);
}

/** Ticks on whole UTC steps of epoch milliseconds. */
export function timeTicks(min: number, max: number, target: number): number[] {
  if (!(max > min)) {
    return Number.isFinite(min) ? [min] : [];
  }
  const step = timeStep(max - min, target);
  const out: number[] = [];
  for (let k = Math.ceil(min / step); k * step <= max; k += 1) {
    out.push(k * step);
  }
  return out;
}

const pad = (value: number, width = 2) => String(value).padStart(width, "0");

/** A UTC label with only the precision the step needs. */
export function formatTime(ms: number, step: number): string {
  const date = new Date(ms);
  if (step >= DAY) {
    return `${date.getUTCFullYear()}-${pad(date.getUTCMonth() + 1)}-${pad(date.getUTCDate())}`;
  }
  const clock = `${pad(date.getUTCHours())}:${pad(date.getUTCMinutes())}`;
  if (step >= MINUTE) {
    return clock;
  }
  if (step >= SECOND) {
    return `${clock}:${pad(date.getUTCSeconds())}`;
  }
  return `${pad(date.getUTCMinutes())}:${pad(date.getUTCSeconds())}.${pad(date.getUTCMilliseconds(), 3)}`;
}

/** A short number label for axes and readouts, such as 15.2k or 0.25. */
export function formatNumber(value: number): string {
  const size = Math.abs(value);
  if (size >= 1e9) {
    return `${Number((value / 1e9).toPrecision(3))}G`;
  }
  if (size >= 1e6) {
    return `${Number((value / 1e6).toPrecision(3))}M`;
  }
  if (size >= 1e4) {
    return `${Number((value / 1e3).toPrecision(3))}k`;
  }
  return String(Number(value.toPrecision(4)));
}
