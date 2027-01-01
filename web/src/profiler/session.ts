import { createSignal } from "solid-js";

import { decode, type Decoded } from "../url";
import type { Capture } from "./source";
import { NO_SOURCES, type ReadSource } from "./sources";
import { profileQuery, SCHEMA, transformsOf, type Window } from "./state";

export const SYSCALL_GROUPS = ["syscall", "class", "process", "thread", "path", "site"] as const;

type Query = Decoded<typeof SCHEMA> & {
  thread: number | null;
  group: (typeof SYSCALL_GROUPS)[number];
  filter: string;
  event: number | null;
  allFrames: boolean;
};

/** Filters local to the selected dashboard frame. */
export interface Session {
  /** The newer capture; the only one unless comparing. */
  head: Capture;
  base: Capture | null;
  query: () => Query;
  set: (values: Partial<Query>) => void;
  /** The capture the panes show, and the base it diffs against, per the show setting. */
  shown: () => { capture: Capture; base: Capture | null };
  /** Resolve an in-flight request by its key, not the current selection. */
  captureFor: (params: Record<string, unknown>) => Capture;
  /** CaptureView's ProfileQuery for the shown capture and the shared filters. */
  params: () => Record<string, unknown>;
  syscalls: (whole?: boolean) => Record<string, unknown>;
  readSource: ReadSource;
}

/** With two captures the first is the base and the second the head, as in `diff a b`. */
export function createSession(
  captures: readonly Capture[],
  fn: string,
  range: Window | null,
  readSource: ReadSource = NO_SOURCES,
  allFrames = false,
): Session {
  const [query, update] = createSignal<Query>({
    ...decode(SCHEMA, ""),
    fn,
    range,
    thread: null,
    group: "syscall",
    filter: "",
    event: null,
    allFrames,
  });
  const set = (values: Partial<Query>) => update((old) => ({ ...old, event: null, ...values }));
  const head = captures.at(-1);
  if (!head) {
    throw new Error("Profile details need a capture");
  }
  const base = captures.length > 1 ? (captures[0] ?? null) : null;

  const shown = () => {
    const mode = base ? query().show : "head";
    if (mode === "base" && base) {
      return { capture: base, base: null };
    }
    // A thread row only identifies a thread within its own capture.
    return { capture: head, base: mode === "diff" && query().thread === null ? base : null };
  };

  const params = () => {
    const { capture, base: against } = shown();
    const request = profileQuery({
      profile: capture.id,
      base: against?.id ?? null,
      granularity: query().g,
      transforms: transformsOf(query().tf),
      range: query().range,
      look: query().allFrames ? "native" : "code",
    });
    const thread = query().thread;
    return thread === null ? request : { ...request, threads: [thread] };
  };

  return {
    head,
    base,
    query,
    set,
    shown,
    captureFor: (request) => {
      const capture = captures.find((item) => item.id === request.profile);
      if (!capture) throw new Error("Unknown capture in profile query");
      return capture;
    },
    params,
    syscalls: (whole) => {
      const { base: _base, ...request } = params();
      if (whole) delete request.range;
      return { ...request, filter: query().filter };
    },
    readSource,
  };
}
