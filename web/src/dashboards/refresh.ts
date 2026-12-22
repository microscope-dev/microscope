import { ApiError } from "../api";
import type { Panel, Query, Result } from "./model";

export interface Answer {
  data?: Result;
  error?: string;
  loading: boolean;
  /** Set while the data is for another time than the one asked for. */
  stale?: boolean;
}

/**
 * Which queries to read again: all of them, all of them for a new window, or the ones a check
 * picks. Data for the old window stays until the new arrives. A picked query starts empty.
 */
export type Refresh = boolean | "window" | ((query: Query) => boolean);

interface Read {
  controller: AbortController;
  answer: Answer;
}

export const queryOf = (panel: Panel): Query =>
  panel.profile ? { profile: panel.profile } : { sql: panel.sql };

// One coordinator per bound source. A result belongs to a query, never a panel ID.
export function refreshes(
  load: (query: Query, signal: AbortSignal) => Promise<Result>,
  publish: (answers: Map<string, Answer>) => void,
) {
  const reads = new Map<string, Read>();
  function notify() {
    publish(new Map(Array.from(reads, ([key, read]) => [key, read.answer])));
  }
  function clear() {
    for (const read of reads.values()) read.controller.abort();
    reads.clear();
  }
  async function start(key: string, query: Query, read: Read) {
    try {
      const data = await load(query, read.controller.signal);
      read.answer = { data, loading: false };
    } catch (error) {
      if (read.controller.signal.aborted) return;
      if (error instanceof ApiError && [401, 403, 404].includes(error.status)) {
        const keys = [...reads.keys()];
        clear();
        publish(
          new Map(keys.map((id) => [id, { error: "Source no longer available", loading: false }])),
        );
        return;
      }
      const message = error instanceof ApiError ? (error.detail ?? error.message) : String(error);
      read.answer = { ...read.answer, error: message, loading: false };
    }
    if (reads.get(key) === read) notify();
  }
  function update(panels: Panel[], refresh: Refresh = false) {
    const queries = new Map(
      panels.map((panel) => queryOf(panel)).map((query) => [JSON.stringify(query), query]),
    );
    for (const [key, read] of reads) {
      if (!queries.has(key)) {
        read.controller.abort();
        reads.delete(key);
      }
    }
    for (const [key, query] of queries) {
      const old = reads.get(key);
      const changed = typeof refresh === "function" && refresh(query);
      if (old && refresh !== true && refresh !== "window" && !changed) continue;
      old?.controller.abort();
      const read = {
        controller: new AbortController(),
        answer: {
          ...(changed ? {} : old?.answer),
          loading: true,
          ...(refresh === "window" && old?.answer.data ? { stale: true } : {}),
        },
      };
      reads.set(key, read);
      void start(key, query, read);
    }
    notify();
  }
  return { update, clear };
}
