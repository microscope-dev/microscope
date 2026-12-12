import type { Tip } from "./draw";
import { type Band, type Visualization, rowIndex, type Shape } from "./visualization";

import styles from "./visualization.module.css";

export interface RowSelection {
  scroll?: { viewport: HTMLElement; signal: AbortSignal };
  active?: number | undefined;
  onActive?(row: number): void;
  selected?: number | null;
  label(row: number): string;
  onSelect(row: number | null): void;
}

function after<T>(items: T[], point: number, edge: (item: T) => number): number {
  let low = 0;
  let high = items.length;
  while (low < high) {
    const mid = (low + high) >>> 1;
    if (edge(items[mid] as T) <= point) {
      low = mid + 1;
    } else {
      high = mid;
    }
  }
  return low;
}

function shapeRows(shapes: Shape[], rows = new Set<number>()): Set<number> {
  for (const shape of shapes) {
    if (shape.select !== undefined) {
      rows.add(rowIndex(shape.select));
    }
    if (shape.type === "group") {
      shapeRows(shape.shapes, rows);
    }
  }
  return rows;
}

function nearest({ spans }: Band, x: number): number {
  const next = after(spans, x, (span) => span[1]);
  const left = spans[next - 1];
  const right = spans[next];
  return left && (!right || x - left[1] < right[0] - x) ? next - 1 : next;
}

let nextId = 0;

/** A virtual listbox: one mounted option, even when an image represents thousands of rows. */
export function interact(
  holder: HTMLElement,
  surface: SVGSVGElement | HTMLCanvasElement,
  tip: Tip,
  { bands, shapes, width, height, caption }: Visualization,
  selection: RowSelection,
): RowSelection["onSelect"] {
  const offsets: number[] = [];
  const rows: number[] = bands ? [] : [...shapeRows(shapes)];
  for (const band of bands ?? []) {
    offsets.push(rows.length);
    for (const span of band.spans) {
      rows.push(span[2]);
    }
  }
  if (rows.length === 0) {
    return () => {};
  }

  holder.style.width = `${width}px`;
  holder.style.maxWidth = "100%";
  holder.tabIndex = 0;
  holder.setAttribute("role", "listbox");
  holder.setAttribute("aria-label", caption || "Visualization");
  holder.setAttribute(
    "aria-description",
    "Use arrow keys to move, Enter to select, Escape to clear.",
  );
  surface.setAttribute("aria-hidden", "true");
  const option = document.createElement("div");
  option.className = styles.option ?? "";
  option.setAttribute("role", "option");
  option.setAttribute("aria-setsize", String(rows.length));
  holder.append(option);
  const id = `visualization-option-${++nextId}`;
  let selected = selection.selected;
  let active = Math.max(0, rows.indexOf(selection.active ?? selected ?? -1));

  function show(index: number): void {
    const row = rows[index];
    if (row === undefined) {
      return;
    }
    active = index;
    option.id = `${id}-${index}`;
    option.textContent = selection.label(row);
    option.setAttribute("aria-posinset", String(index + 1));
    option.setAttribute("aria-selected", String(row === selected));
    holder.setAttribute("aria-activedescendant", option.id);
    if (bands) {
      const depth = after(offsets, index, (offset) => offset) - 1;
      const band = bands[depth] as Band;
      const [left, right] = band.spans[index - (offsets[depth] as number)] as Band["spans"][number];
      option.style.left = `${(100 * left) / width}%`;
      option.style.top = `${(100 * band.top) / height}%`;
      option.style.width = `${(100 * (right - left)) / width}%`;
      option.style.height = `${(100 * (band.end - band.top)) / height}%`;
    }
  }
  show(active);

  function choose(row: number | null): void {
    selected = row;
    show(row === null || rows[active] === row ? active : rows.indexOf(row));
    selection.onSelect(row);
  }

  holder.addEventListener("keydown", (event) => {
    const { key } = event;
    if (key === "Enter" || key === " ") {
      choose(rows[active] as number);
    } else if (key === "Escape") {
      choose(null);
    } else if (key === "Home" || key === "End") {
      show(key === "Home" ? 0 : rows.length - 1);
    } else if (key === "ArrowLeft" || key === "ArrowRight") {
      show(active + (key === "ArrowLeft" ? -1 : 1));
    } else if (key === "ArrowUp" || key === "ArrowDown") {
      const step = key === "ArrowUp" ? -1 : 1;
      const depth = after(offsets, active, (offset) => offset) - 1;
      const next = bands?.[depth + step];
      if (next && bands) {
        const line = bands[depth] as Band;
        const [left, right] = line.spans[
          active - (offsets[depth] as number)
        ] as Band["spans"][number];
        show((offsets[depth + step] as number) + nearest(next, (left + right) / 2));
      } else if (!bands || bands.length === 1) {
        show(active + step);
      }
    } else {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    const row = rows[active];
    if (row !== undefined) selection.onActive?.(row);
    tip.hide();
    option.scrollIntoView({ block: "nearest", inline: "nearest" });
  });

  if (bands) {
    const hit = (event: MouseEvent) => {
      const box = surface.getBoundingClientRect();
      const x = ((event.clientX - box.left) * width) / box.width;
      const y = ((event.clientY - box.top) * height) / box.height;
      const depth = after(bands, y, (band) => band.end);
      const band = bands[depth];
      if (!band || !(y >= band.top)) {
        return -1;
      }
      const column = after(band.spans, x, (span) => span[1]);
      const span = band.spans[column];
      return span && x >= span[0] ? (offsets[depth] as number) + column : -1;
    };
    holder.addEventListener("click", (event) => {
      const index = hit(event);
      const row = rows[index];
      if (row !== undefined) {
        active = index;
        choose(row);
      }
    });
    holder.addEventListener("mousemove", (event) => {
      const row = rows[hit(event)];
      surface.style.cursor = row === undefined ? "" : "pointer";
      if (row === undefined) {
        tip.hide();
      } else {
        tip.show(selection.label(row), event);
      }
    });
    holder.addEventListener("mouseleave", () => tip.hide());
  }
  return choose;
}
