import { duration } from "../requests/span";

/** A stretch of the trace's time, in nanoseconds from the first span. */
export interface Window {
  from: number;
  to: number;
}

/** Round times to mark across a window, at most `most` of them apart from its start. */
export function ticks({ from, to }: Window, most: number): { at: number; label: string }[] {
  const width = to - from;
  if (!(width > 0)) return [];
  const power = 10 ** Math.floor(Math.log10(width / most));
  const step = [1, 2, 5, 10].map((n) => n * power).find((size) => width / size <= most) ?? width;
  const [unit, scale] =
    to >= 1e9
      ? (["s", 1e9] as const)
      : to >= 1e6
        ? (["ms", 1e6] as const)
        : to >= 1e3
          ? (["µs", 1e3] as const)
          : (["ns", 1] as const);
  // Zoomed in, neighbors only differ in their last digits.
  const digits = Math.max(0, -Math.floor(Math.log10(step / scale) + 1e-9));
  const marks: { at: number; label: string }[] = [];
  for (let i = Math.ceil(from / step); i * step <= to; i += 1) {
    const at = i * step;
    marks.push({ at, label: at === 0 ? "0" : `${(at / scale).toFixed(digits)} ${unit}` });
  }
  return marks;
}

/** When something happened, from the start of the trace. */
export const since = (at: number): string => `${at < 0 ? "" : "+"}${duration(at)}`;
