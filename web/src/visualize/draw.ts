import { assert } from "./assert";
import { buildCanvas } from "./canvas";
import type { Control } from "./protocol";
import {
  contextFor,
  type DrawState,
  failureText,
  type Sandbox,
  type VisualModule,
} from "./sandbox";
import { interact, type RowSelection } from "./selection";
import { buildSvg } from "./svg";
import { MOST_SHAPES, type Visualization, rowIndex, type Shape } from "./visualization";

import styles from "./visualization.module.css";

export type OnSelect = (path: string) => void;
export type OnHover = (path: string | null) => void;

export const MOST_SVG_SHAPES = 2_000;

let generation = 0;

export interface RowDrawOptions extends RowSelection {
  signal: AbortSignal;
  rowCount: number;
  height?: number;
  paths?: Record<string, string | null>;
  zones?: readonly (readonly [bigint, bigint, string])[];
  state?: DrawState;
  onControls?: (controls: Control[]) => void;
  onHover?: OnHover;
}

/** Abort on replacement or unmount. Only input and the drawing context reach the worker. */
export async function drawRows(
  sandbox: Sandbox,
  module: VisualModule,
  input: unknown,
  width: number,
  selection: RowDrawOptions,
): Promise<{
  element: HTMLElement;
  caption: string;
  controls: Control[];
  plot: Pick<Visualization, "timeAxis" | "bands" | "width">;
} | null> {
  const { signal, rowCount, height, paths, zones, state, onControls, onHover } = selection;
  const card = `rows:${++generation}`;
  const context = contextFor(null, paths ?? {}, width, {
    ...(height !== undefined && { height }),
    ...(zones !== undefined && { zones }),
  });
  const result = await sandbox.draw(card, module, input, context, {
    signal,
    ...(state !== undefined && { state }),
    rowCount,
  });
  if (signal.aborted) {
    return null;
  }
  switch (result.kind) {
    case "failed":
      if (result.controls.length > 0) {
        onControls?.(result.controls);
      }
      throw new Error(failureText(result.failure));
    case "timeout":
      throw new Error("Drawing timed out");
  }
  onControls?.(result.controls);
  const { visualization } = result;
  const element = buildVisualization(
    visualization,
    undefined,
    {
      ...selection,
      onSelect: (row) => {
        if (!signal.aborted) {
          selection.onSelect(row);
        }
      },
    },
    onHover,
  );
  const { timeAxis, bands, width: plotWidth } = visualization;
  return {
    element,
    caption: visualization.caption ?? "",
    controls: result.controls,
    plot: { ...(timeAxis && { timeAxis }), ...(bands && { bands }), width: plotWidth },
  };
}

export function countShapes(shapes: Shape[]): number {
  let count = 0;
  for (const shape of shapes) {
    count += 1;
    if (shape.type === "group") {
      count += countShapes(shape.shapes);
    }
  }
  return count;
}

/**
 * Builds a validated visualization: as SVG up to 2,000 shapes, where each shape is an element people
 * can tab to, and past that on a canvas, which stays fast and hit-tests shapes itself.
 */
export function buildVisualization(
  visualization: Visualization,
  onSelect?: OnSelect,
  rows?: RowSelection,
  onHover?: OnHover,
): HTMLElement {
  const holder = document.createElement("div");
  holder.className = styles.holder ?? "";
  const tip = new Tip(holder, rows?.scroll?.viewport);
  rows?.scroll?.viewport.addEventListener("scroll", () => tip.hide(), {
    signal: rows.scroll.signal,
  });
  const count = countShapes(visualization.shapes);
  assert(count <= MOST_SHAPES, `visualization holds ${count} shapes, past ${MOST_SHAPES}`);
  const selection =
    rows ??
    (visualization.bands && onSelect
      ? {
          label: (row: number) => `Row ${row + 1}`,
          onSelect: (row: number | null) => {
            if (row !== null) onSelect(`rows[${row}]`);
          },
        }
      : undefined);
  let choose = selection?.onSelect;
  const select = visualization.bands
    ? undefined
    : selection
      ? (path: string) => choose?.(rowIndex(path))
      : onSelect;
  const surface =
    count > MOST_SVG_SHAPES
      ? buildCanvas(visualization, tip, select, onHover)
      : buildSvg(
          visualization,
          select,
          visualization.bands ? undefined : tip,
          selection !== undefined,
          onHover,
        );
  holder.append(surface, tip.element);
  if (selection) {
    choose = interact(holder, surface, tip, visualization, selection);
  }
  return holder;
}

export class Tip {
  readonly element: HTMLDivElement;
  private readonly holder: HTMLElement;
  private readonly viewport: HTMLElement | undefined;

  constructor(holder: HTMLElement, viewport?: HTMLElement) {
    this.holder = holder;
    this.viewport = viewport;
    this.element = document.createElement("div");
    this.element.className = styles.tip ?? "";
    this.element.setAttribute("role", "tooltip");
    this.element.hidden = true;
  }

  show(text: string, event: MouseEvent): void {
    const bounds = this.holder.getBoundingClientRect();
    const clip = this.viewport?.getBoundingClientRect() ?? bounds;
    const top = Math.max(bounds.top, clip.top);
    const height = Math.min(bounds.bottom, clip.bottom) - top;
    if (this.element.textContent !== text) this.element.textContent = text;
    this.element.style.maxHeight = `${height}px`;
    this.element.hidden = false;
    const tip = this.element.getBoundingClientRect();
    this.element.style.left = `${tipOffset(event.clientX - bounds.left, bounds.width, tip.width)}px`;
    this.element.style.top = `${top - bounds.top + tipOffset(event.clientY - top, height, tip.height)}px`;
  }

  hide(): void {
    this.element.hidden = true;
  }
}

function tipOffset(pointer: number, size: number, extent: number): number {
  const gap = 12;
  if (pointer + gap + extent <= size) return pointer + gap;
  return Math.max(0, Math.min(size - extent, pointer - gap - extent));
}

export function pixelIndex(offset: number, size: number, count: number): number {
  return Math.min(count - 1, Math.max(0, Math.floor((offset / size) * count)));
}

export function pixelName(title: string | undefined, column: number, row: number): string {
  const place = `column ${column}, row ${row}`;
  return title === undefined ? place : `${title}: ${place}`;
}
