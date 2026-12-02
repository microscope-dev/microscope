/** Messages between the profiler page and its engine Worker. Every request gets one reply. */

export type ToWorker =
  | {
      id: number;
      type: "open";
      slot: number;
      meta: { id: string; name: string };
      bytes: ArrayBuffer;
    }
  | { id: number; type: "query"; slot: number; method: string; params: unknown }
  | { id: number; type: "close"; slot: number };

export type FromWorker =
  | { id: number; ok: true; value: unknown; binary: ArrayBuffer; ms: number; memory: number }
  | { id: number; ok: false; kind: "invalid" | "failed"; message: string };
