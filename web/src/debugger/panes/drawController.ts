import { createSignal, onSettled } from "solid-js";

import { assert } from "../../visualize/assert";
import type { RendererInfo, Value } from "../../visualize/decode";
import { type Control, rawVisualValue } from "../../visualize/protocol";
import {
  contextFor,
  DRAW_TIMEOUT,
  type DrawState,
  failureText,
  type Outcome,
  Sandbox,
  type VisualModule,
} from "../../visualize/sandbox";
import { inputRows } from "../../visualize/table";
import type { Visualization } from "../../visualize/visualization";

/** Where cards draw from: the selected frame at one stop, with the views as they are now. */
export interface At {
  frameId: number;
  epoch: number;
  views: number;
}

export type Inputs = Record<string, Value>;

export interface Job {
  epoch: number;
  key: string;
  source: VisualModule;
  renderer: RendererInfo;
  inputs: Inputs;
  rawInputs?: Uint8Array;
  paths: Record<string, string | null>;
  pathOffsets: Record<string, number>;
  state: DrawState;
}

export type Shown =
  | {
      epoch: number;
      visualization: Visualization;
      renderer: RendererInfo;
      inputs: Inputs;
      paths: Job["paths"];
      pathOffsets: Job["pathOffsets"];
      controls: Control[];
    }
  | { epoch: number; problem: string; inputs: Inputs | null; controls: Control[] };

let shared: Sandbox | null = null;

/** The page's one sandbox, made again if its frame was lost. */
function sandbox(): Sandbox {
  if (shared?.spent) {
    shared.dispose();
    shared = null;
  }
  shared ??= new Sandbox("/visualizer-frame");
  return shared;
}

export function releaseSandbox(id: string): void {
  shared?.release(id);
}

export const errorMessage = (error: unknown) =>
  error instanceof Error ? error.message : String(error);

/**
 * What a card last drew, so a visualizer can mark what changed since the stop before. Keyed by
 * path and renderer; a new session starts with none.
 */
export class History {
  readonly #drawn = new Map<
    string,
    { epoch: number; inputs: Record<string, Value>; rawInputs: Uint8Array | undefined }[]
  >();

  before(key: string, epoch: number): unknown {
    const earlier = (this.#drawn.get(key) ?? []).filter((entry) => entry.epoch < epoch);
    const prev = earlier.at(-1);
    if (prev === undefined) return null;
    return prev.rawInputs ? rawVisualValue(prev.rawInputs) : prev.inputs;
  }

  remember(
    key: string,
    epoch: number,
    inputs: Record<string, Value>,
    rawInputs?: Uint8Array,
  ): void {
    const entries = (this.#drawn.get(key) ?? []).filter((entry) => entry.epoch !== epoch);
    entries.push({ epoch, inputs, rawInputs });
    entries.sort((a, b) => a.epoch - b.epoch);
    this.#drawn.set(key, entries.slice(-4));
  }

  clear(): void {
    this.#drawn.clear();
  }
}

/** A card draws again when its width changes by this many pixels. */
const RESIZED = 8;

export function outcomeProblem(outcome: Outcome): string | null {
  switch (outcome.kind) {
    case "timeout":
      return `The renderer took longer than ${DRAW_TIMEOUT / 1_000} s, so Microscope stopped it.`;
    case "failed":
      return failureText(outcome.failure);
    case "visualization":
      return null;
  }
}

export function originLabel(origin: string): string {
  return origin === "built-in" ? "built-in" : (origin.split("/").at(-1) ?? origin);
}

// A visualizer's selection must never become an outgoing debugger expression.
export function selectedInput(
  inputs: Inputs,
  paths: Job["paths"],
  part: string,
  pathOffsets: Record<string, number> = {},
): string | undefined {
  for (const [name, input] of Object.entries(inputs)) {
    const base = paths[name] ?? name;
    if (part !== base && !part.startsWith(`${base}.`) && !part.startsWith(`${base}[`)) continue;
    let value: Value = input;
    let firstOffset = pathOffsets[name] ?? 0;
    for (const match of part.slice(base.length).matchAll(/([A-Za-z_]\w*)|\[(\d+)\]/gu)) {
      const member = match[1];
      const index = match[2];
      if (typeof value !== "object" || value === null) return undefined;
      if (index !== undefined) {
        const idx = Number(index) - firstOffset;
        firstOffset = 0;
        if (idx < 0 || !Object.hasOwn(value, String(idx))) return undefined;
        value = (value as Record<string, Value>)[String(idx)] as Value;
      } else if (member !== undefined) {
        firstOffset = 0;
        if (!Object.hasOwn(value, member)) return undefined;
        value = (value as Inputs)[member] as Value;
      }
    }
    if (typeof value !== "object" || value === null) return String(value);
    const rows = inputRows({ [name]: value });
    return (
      Array.from({ length: Math.min(rows.count, 16) }, (_, i) => rows.row(i).join(": ")).join(
        ", ",
      ) + (rows.count > 16 ? "…" : "")
    );
  }
  return undefined;
}

/**
 * Keeps at most one sandbox draw in flight per card and draws only the latest job, at most once
 * a frame. A result from an older stop than the one shown is dropped.
 */
export function useDrawQueue(options: {
  id: string;
  holder: () => HTMLElement | null;
  body: () => HTMLElement | null;
  shownFor: (job: Job, outcome: Outcome) => Shown;
  history: History;
}): {
  shown: () => Shown | null;
  busy: () => boolean;
  draw(job: Job): void;
  fail(epoch: number, problem: string): void;
} {
  const [shown, setShown] = createSignal<Shown | null>(null);
  const [drawing, setDrawing] = createSignal(false);

  let current: Shown | null = null;
  let wanted: Job | null = null;
  let busy = false;
  let frame: number | null = null;
  let mounted = true;
  let started: Job | null = null;
  let startedWidth = 0;
  let generation = 0;
  let wantedGeneration = 0;

  const show = (next: Shown, asked: number) => {
    if (mounted && asked === generation) {
      current = next;
      setShown(next);
    }
  };

  const pump = () => {
    if (busy || frame !== null || wanted === null) {
      return;
    }
    frame = requestAnimationFrame(() => {
      frame = null;
      const job = wanted;
      const asked = wantedGeneration;
      wanted = null;
      if (job === null || !mounted) {
        setDrawing(false);
        return;
      }
      assert(!busy, `card ${options.id} starts a draw with one running`);
      busy = true;
      setDrawing(true);
      started = job;
      startedWidth = offeredWidth(options.holder(), options.body());
      const context = contextFor(
        options.history.before(job.key, job.epoch),
        job.paths,
        startedWidth,
        {
          ...(Object.keys(job.pathOffsets).length > 0 && { pathOffsets: job.pathOffsets }),
        },
      );
      const finish = async () => {
        const inputPayload = job.rawInputs ? rawVisualValue(job.rawInputs) : job.inputs;
        const outcome = await sandbox().draw(options.id, job.source, inputPayload, context, {
          state: job.state,
        });
        assert(busy, `card ${options.id} finished a draw it did not start`);
        busy = false;
        show(options.shownFor(job, outcome), asked);
        pump();
        if (!busy && frame === null) {
          setDrawing(false);
        }
      };
      finish().catch(() => {});
    });
  };

  const draw = (job: Job) => {
    generation += 1;
    wanted = job;
    wantedGeneration = generation;
    pump();
  };

  const fail = (epoch: number, problem: string) => {
    generation += 1;
    wanted = null;
    started = null;
    show({ epoch, problem, inputs: null, controls: current?.controls ?? [] }, generation);
  };

  onSettled(() => {
    mounted = true;
    const element = options.holder();
    assert(element !== null, "a draw queue mounted without its card");
    const observer = new ResizeObserver(() => {
      const job = started;
      const width = offeredWidth(options.holder(), options.body());
      if (job !== null && wanted === null && Math.abs(width - startedWidth) >= RESIZED) {
        wanted = job;
        wantedGeneration = generation;
        pump();
      }
    });
    observer.observe(element);
    return () => {
      observer.disconnect();
      mounted = false;
      if (frame !== null) {
        cancelAnimationFrame(frame);
        frame = null;
      }
      current = null;
    };
  });

  return { shown, busy: drawing, draw, fail };
}

function offeredWidth(card: HTMLElement | null, body: HTMLElement | null): number {
  if (card === null || body === null) {
    return 600;
  }
  const style = getComputedStyle(body);
  // oxlint-disable-next-line unicorn/prefer-number-coercion -- the padding ends in px, which Number rejects
  const padding = Number.parseFloat(style.paddingLeft) + Number.parseFloat(style.paddingRight);
  return Math.floor(card.clientWidth - padding) || 600;
}
