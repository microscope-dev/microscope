/** The capture workspace's URL state, and the CaptureView query it asks for. */
import { type Codec, type Filter, filters, oneOf, text } from "../url";

export const GRANULARITIES = ["function", "line", "address", "physical"] as const;
export type Granularity = (typeof GRANULARITIES)[number];

export const SYSCALL_GROUPS = ["syscall", "class", "process", "thread", "path", "site"] as const;

/** A window of the capture, in nanoseconds from its start. */
export interface Window {
  start: number;
  end: number;
}

/** A window as start-end whole nanoseconds. */
export function window(): Codec<Window | null> {
  return {
    fallback: null,
    parse: (raw) => {
      const found = /^(\d{1,15})-(\d{1,15})$/u.exec(raw);
      if (!found) {
        return null;
      }
      const start = Number(found[1]);
      const end = Number(found[2]);
      return start < end ? { start, end } : null;
    },
    format: (value) => (value ? `${value.start}-${value.end}` : ""),
    equal: (a, b) => (a === null || b === null ? a === b : a.start === b.start && a.end === b.end),
  };
}

export const SCHEMA = {
  /** Highlights matching frames and narrows the tables. */
  q: text(),
  g: oneOf(GRANULARITIES, "function"),
  tree: oneOf(["top", "bottom"] as const, "top"),
  /** The function whose callers and callees are open. */
  fn: text(),
  /** The flamegraph's zoomed frame, as a stack path. */
  fg: text(),
  /** Stack filters in order, as op:name. */
  tf: filters(),
  /** With two captures: their difference, or one of them alone. */
  show: oneOf(["diff", "head", "base"] as const, "diff"),
  range: window(),
  /** How the syscall summary groups calls. */
  sg: oneOf(SYSCALL_GROUPS, "syscall"),
  /** An strace-style syscall filter, such as trace=read,write. */
  sf: text(),
  /** The syscall log event whose arguments and stack are open. */
  ev: text(),
  /** server: a cloud capture stays on services, which answers its queries, however small. */
  engine: oneOf(["auto", "server"] as const, "auto"),
};

export type TransformOp = "focus" | "drop" | "merge";

export interface Transform {
  op: TransformOp;
  name: string;
}

const OPS: readonly TransformOp[] = ["focus", "drop", "merge"];

/** The stack filters in the URL. Ones this version does not know are left out. */
export function transformsOf(tf: readonly Filter[]): Transform[] {
  return tf.flatMap((each) => {
    const op = OPS.find((known) => known === each.key);
    return op && each.value !== "" ? [{ op, name: each.value }] : [];
  });
}

export function describeTransform(transform: Transform): string {
  switch (transform.op) {
    case "focus":
      return "focus on";
    case "drop":
      return "hide stacks through";
    case "merge":
      return "merge away";
  }
}

export interface QueryInput {
  profile: string;
  base: string | null;
  granularity: Granularity;
  transforms: readonly Transform[];
  range: Window | null;
}

/** CaptureView's ProfileQuery for the panes' shared filters. */
export function profileQuery(input: QueryInput): Record<string, unknown> {
  return {
    profile: input.profile,
    granularity: input.granularity,
    transforms: input.transforms,
    ...(input.range ? { range: [input.range.start, input.range.end] } : {}),
    // The base keeps its whole span: a window of one capture's clock means nothing in another.
    ...(input.base === null ? {} : { base: { profile: input.base } }),
  };
}
