import { createEffect, createSignal, onCleanup, untrack } from "solid-js";

import { ApiError, getJson, isRecord } from "../../api";
import type { Source } from "../Board";
import type { Result } from "../model";
import { createProfiles } from "../profiles";
import { sqlReader, sqlRequest } from "../sql";
import { sameQuery } from "./charts";
import { command } from "./draft";

interface Request {
  source: Source;
  sql: string;
  profile: boolean;
}

function requireSql({ kind }: Source) {
  if (kind === "capture") throw new Error("SQL requires a telemetry run or a hosted project");
}

function messageOf(reason: unknown) {
  if (reason instanceof ApiError) return reason.detail ?? reason.message;
  return reason instanceof Error ? reason.message : String(reason);
}

/** Runs a panel's query. It keeps the last answer while the query or the time changes. */
export function createPreview(
  source: () => Source,
  profiled: () => boolean,
  sql: () => string,
  arrived: (result: Result) => void,
) {
  const read = (): Request => ({ source: source(), sql: sql(), profile: profiled() });
  const [answer, setAnswer] = createSignal<(Request & { result: Result }) | null>(null);
  const [plan, setPlan] = createSignal("");
  const [error, fail] = createSignal("");
  const [status, notify] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const profiles = createProfiles();
  let active: AbortController | undefined;

  function stop() {
    active?.abort();
    active = undefined;
    profiles.dispose();
    setBusy(false);
  }

  async function perform(work: (signal: AbortSignal) => Promise<void>) {
    stop();
    fail("");
    notify("");
    const controller = new AbortController();
    active = controller;
    const { signal } = controller;
    setBusy(true);
    try {
      await work(signal);
    } catch (reason) {
      if (!signal.aborted) fail(messageOf(reason));
    } finally {
      if (!signal.aborted) setBusy(false);
    }
  }

  async function profile({ source: from }: Request, signal: AbortSignal) {
    if (from.active) throw new Error("CPU will be available when recording finishes");
    if (from.server) profiles.openServer(from.server);
    else if (from.inputs.length > 0) await profiles.open(from.inputs);
    else if (from.kind !== "cloud") throw new Error("No CPU capture for this run");
    return profiles.read(from.scope, signal);
  }

  async function rows({ source: from, sql: text }: Request, signal: AbortSignal) {
    requireSql(from);
    const reader = sqlReader();
    signal.addEventListener("abort", reader.dispose, { once: true });
    try {
      return await reader.read(from.kind === "run", from.scope, text, signal);
    } finally {
      reader.dispose();
    }
  }

  /** `replaced` stands in for the query when it was only just replaced. */
  const run = (replaced?: string) =>
    perform(async (signal) => {
      const current = untrack(read);
      const request = replaced === undefined ? current : { ...current, sql: replaced };
      const started = performance.now();
      const result = await (request.profile ? profile(request, signal) : rows(request, signal));
      if (signal.aborted) return;
      setAnswer({ ...request, result });
      if (result.kind === "rows")
        notify(
          `${result.rows.length} rows in ${Math.round(performance.now() - started)} ms${result.truncated ? " · truncated" : ""}`,
        );
      arrived(result);
    });

  const explain = () =>
    perform(async (signal) => {
      const from = untrack(source);
      requireSql(from);
      const text = await sqlRequest(from.kind === "run", from.scope, untrack(sql), signal, true);
      if (!signal.aborted) setPlan(text);
    });

  const copy = () =>
    perform(async (signal) => {
      const from = untrack(source);
      requireSql(from);
      const local = from.kind === "run";
      const meta = local ? await getJson("/api/run", { signal }) : null;
      const id = isRecord(meta) && typeof meta.run_id === "string" ? meta.run_id : undefined;
      signal.throwIfAborted();
      await navigator.clipboard.writeText(command(untrack(sql), from, id));
      if (!signal.aborted) notify(local && !id ? "Copied for latest run" : "Copied CLI command");
    });

  createEffect(
    () => [source(), profiled()] as const,
    () => {
      setPlan("");
      void run();
    },
  );
  onCleanup(stop);

  const shown = () => {
    const last = answer();
    return last?.profile === profiled() ? last : null;
  };
  return {
    run,
    explain,
    copy,
    stop,
    /** Drop what belonged to the query before this edit. */
    edited: () => {
      stop();
      setPlan("");
      fail("");
    },
    result: () => shown()?.result ?? null,
    /** Whether the result is for another query or another time. */
    stale: () => {
      const last = shown();
      if (!last) return false;
      return last.source !== source() || (!last.profile && !sameQuery(last.sql, sql()));
    },
    plan,
    error,
    status,
    busy,
  };
}

export type Preview = ReturnType<typeof createPreview>;
