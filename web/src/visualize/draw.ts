import { assert } from "./assert";
import { buildCanvas } from "./canvas";
import { closeImages, MOST_SHAPES, type Picture, rowIndex, type Shape, validate } from "./picture";
import { contextFor, failureText, type RendererCode, type Sandbox } from "./sandbox";
import { interact, type RowSelection } from "./selection";
import { buildSvg } from "./svg";

import styles from "./picture.module.css";

export type OnSelect = (path: string) => void;

export const MOST_SVG_SHAPES = 2_000;

let generation = 0;

/** Abort on replacement or unmount. Only input and the drawing context reach the worker. */
export async function drawRows<T extends { rows: readonly unknown[] }>(
  sandbox: Sandbox,
  renderer: RendererCode,
  input: T,
  width: number,
  selection: RowSelection & { signal: AbortSignal },
): Promise<{ element: HTMLElement; caption: string } | null> {
  const { signal } = selection;
  const card = `rows:${++generation}`;
  const count = input.rows.length;
  const result = await sandbox.draw(card, renderer, input, contextFor(null, {}, width), signal);
  try {
    if (signal.aborted) {
      return null;
    }
    switch (result.kind) {
      case "failed":
        throw new Error(failureText(result.failure));
      case "timeout":
        throw new Error("Drawing timed out");
      case "live":
        throw new Error("Expected microscope.draw, not microscope.live");
    }
    const picture = validate(result.picture, count);
    const element = buildPicture(picture, undefined, {
      ...selection,
      onSelect: (row) => {
        if (!signal.aborted) {
          selection.onSelect(row);
        }
      },
    });
    return { element, caption: picture.caption ?? "" };
  } finally {
    if (result.kind === "picture") {
      closeImages(result.picture);
    }
  }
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
 * Builds a validated picture: as SVG up to 2,000 shapes, where each shape is an element people
 * can tab to, and past that on a canvas, which stays fast and hit-tests shapes itself.
 */
export function buildPicture(
  picture: Picture,
  onSelect?: OnSelect,
  rows?: RowSelection,
): HTMLElement {
  const holder = document.createElement("div");
  holder.className = styles.holder ?? "";
  const tip = new Tip(holder);
  const count = countShapes(picture.shapes);
  assert(count <= MOST_SHAPES, `picture holds ${count} shapes, past ${MOST_SHAPES}`);
  const selection =
    rows ??
    (picture.bands && onSelect
      ? {
          label: (row: number) => `Row ${row + 1}`,
          onSelect: (row: number | null) => {
            if (row !== null) onSelect(`rows[${row}]`);
          },
        }
      : undefined);
  let choose = selection?.onSelect;
  const select = picture.bands
    ? undefined
    : selection
      ? (path: string) => choose?.(rowIndex(path))
      : onSelect;
  const surface =
    count > MOST_SVG_SHAPES
      ? buildCanvas(picture, tip, select)
      : buildSvg(picture, select, picture.bands ? undefined : tip, selection !== undefined);
  holder.append(surface, tip.element);
  if (selection) {
    choose = interact(holder, surface, tip, picture, selection);
  }
  return holder;
}

export class Tip {
  readonly element: HTMLDivElement;
  private readonly holder: HTMLElement;

  constructor(holder: HTMLElement) {
    this.holder = holder;
    this.element = document.createElement("div");
    this.element.className = styles.tip ?? "";
    this.element.setAttribute("role", "tooltip");
    this.element.hidden = true;
  }

  show(text: string, event: MouseEvent): void {
    const bounds = this.holder.getBoundingClientRect();
    this.element.textContent = text;
    this.element.style.left = `${event.clientX - bounds.left + 12}px`;
    this.element.style.top = `${event.clientY - bounds.top + 12}px`;
    this.element.hidden = false;
  }

  hide(): void {
    this.element.hidden = true;
  }
}

export function pixelIndex(offset: number, size: number, count: number): number {
  return Math.min(count - 1, Math.max(0, Math.floor((offset / size) * count)));
}

export function pixelName(title: string | undefined, column: number, row: number): string {
  const place = `column ${column}, row ${row}`;
  return title === undefined ? place : `${title}: ${place}`;
}
