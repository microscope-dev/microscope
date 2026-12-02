import type { Decoded } from "../url";
import type { Capture } from "./source";
import { NO_SOURCES, type ReadSource } from "./sources";
import { profileQuery, type SCHEMA, transformsOf } from "./state";

export type Query = Decoded<typeof SCHEMA>;

/** What every pane of a capture workspace shares: the captures and the URL state. */
export interface Session {
  captures: readonly Capture[];
  /** The newer capture; the only one unless comparing. */
  head: Capture;
  base: Capture | null;
  query: () => Query;
  set: (values: Partial<Query>, options?: { replace?: boolean }) => void;
  /** The capture the panes show, and the base it diffs against, per the show setting. */
  shown: () => { capture: Capture; base: Capture | null };
  /** CaptureView's ProfileQuery for the shown capture and the shared filters. */
  params: () => Record<string, unknown>;
  /**
   * SyscallQuery for the shown capture alone: the shared stack filters and syscall filter,
   * and the time window unless `whole`, as a heatmap that picks windows needs.
   */
  syscalls: (whole?: boolean) => Record<string, unknown>;
  /** Brings a pane to the front, such as Show in Flamegraph does. */
  reveal: (pane: string) => void;
  readSource: ReadSource;
}

/** With two captures the first is the base and the second the head, as in `diff a b`. */
export function createSession(
  captures: readonly Capture[],
  url: [Session["query"], Session["set"]],
  reveal: (pane: string) => void,
  readSource: ReadSource = NO_SOURCES,
): Session {
  const [query, set] = url;
  const head = captures.at(-1);
  if (!head) {
    throw new Error("a capture workspace needs a capture");
  }
  const base = captures.length > 1 ? (captures[0] ?? null) : null;

  const shown = () => {
    const mode = base ? query().show : "head";
    if (mode === "base" && base) {
      return { capture: base, base: null };
    }
    return { capture: head, base: mode === "diff" ? base : null };
  };

  const params = () => {
    const { capture, base: against } = shown();
    return profileQuery({
      profile: capture.id,
      base: against?.id ?? null,
      granularity: query().g,
      transforms: transformsOf(query().tf),
      range: query().range,
    });
  };

  const syscalls = (whole = false) =>
    profileQuery({
      profile: shown().capture.id,
      base: null,
      granularity: query().g,
      transforms: transformsOf(query().tf),
      range: whole ? null : query().range,
    });

  return {
    captures,
    head,
    base,
    query,
    set,
    shown,
    params,
    syscalls: (whole) => ({ ...syscalls(whole), filter: query().sf }),
    reveal,
    readSource,
  };
}
