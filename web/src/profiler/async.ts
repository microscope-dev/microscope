import { createEffect, createMemo, createSignal } from "solid-js";

export type Loaded<T> =
  | { kind: "loading"; last: T | null }
  | { kind: "ready"; value: T }
  | { kind: "error"; error: unknown; last: T | null };

/**
 * Loads a value for a JSON-able key, again whenever the key changes. An answer for a key that
 * has since changed is dropped, so a slow query never overwrites a newer one. The last value
 * stays available while the next loads, so panes keep showing data instead of flashing empty.
 * The signal aborts once the answer can no longer be shown, so long loads can stop early.
 */
export function createLoad<K, T>(
  key: () => K | null,
  load: (key: K, signal: AbortSignal) => Promise<T>,
): () => Loaded<T> {
  const [state, setState] = createSignal<Loaded<T>>({ kind: "loading", last: null });
  const text = createMemo(() => {
    const value = key();
    return value === null ? null : JSON.stringify(value);
  });
  let generation = 0;
  const last = (current: Loaded<T>) => (current.kind === "ready" ? current.value : current.last);

  createEffect(text, (raw) => {
    generation += 1;
    const mine = generation;
    if (raw === null) {
      return;
    }
    setState((current) => ({ kind: "loading", last: last(current) }));
    const abort = new AbortController();
    const run = async () => {
      try {
        const value = await load(JSON.parse(raw) as K, abort.signal);
        if (mine === generation) {
          setState({ kind: "ready", value });
        }
      } catch (error) {
        if (mine === generation) {
          setState((current) => ({ kind: "error", error, last: last(current) }));
        }
      }
    };
    void run();
    return () => abort.abort();
  });
  return state;
}

/** The value to show: the current one, or the last while the next loads. */
export function shown<T>(state: Loaded<T>): T | null {
  return state.kind === "ready" ? state.value : state.last;
}
