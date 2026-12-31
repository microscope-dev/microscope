import { afterEach, expect, it, vi } from "vitest";

import { buildVisualization } from "../src/visualize/draw";
import type { Shape, Visualization } from "../src/visualize/visualization";

const mounted: HTMLElement[] = [];
afterEach(() => {
  for (const el of mounted.splice(0)) el.remove();
  vi.unstubAllGlobals();
});

function buildConformanceDrawing(shapeCount: number): Visualization {
  const shapes: Shape[] = [];
  for (let i = 0; i < shapeCount - 6; i++) {
    shapes.push({
      type: "rect",
      x: i % 200,
      y: 0,
      width: 1,
      height: 1,
      fill: "#eeeeee",
    });
  }
  shapes.push(
    {
      type: "group",
      x: 20,
      y: 30,
      shapes: [
        {
          type: "rect",
          x: 10,
          y: 10,
          width: 40,
          height: 30,
          radius: 4,
          fill: "#17589c",
          title: "grouped",
          select: "group[0]",
        },
      ],
    },
    {
      type: "rect",
      x: 45,
      y: 45,
      width: 25,
      height: 25,
      fill: "#e15759",
      opacity: 0.8,
      title: "top-overlap",
      select: "overlap[0]",
    },
    {
      type: "rect",
      x: 100,
      y: 20,
      width: 40,
      height: 40,
      fill: "transparent",
      title: "transparent-hit",
      select: "overlay[0]",
    },
    {
      type: "line",
      x1: 20,
      y1: 100,
      x2: 180,
      y2: 100,
      stroke: "#b3152b",
      strokeWidth: 1,
      title: "stroke-hit",
      select: "line[0]",
    },
    {
      type: "image",
      x: 160,
      y: 20,
      width: 40,
      height: 40,
      columns: 4,
      rows: 4,
      smooth: false,
      pixels: new Uint8Array(4 * 4 * 4).fill(0x80),
      title: "grid",
      select: "grid",
    },
  );
  return {
    type: "visualization",
    width: 240,
    height: 140,
    caption: `${shapeCount} shapes`,
    shapes,
  };
}

it.each([
  { shapeCount: 2000, expectedKind: "svg", theme: "light", dpr: 1 },
  { shapeCount: 2001, expectedKind: "canvas", theme: "light", dpr: 2 },
  { shapeCount: 2000, expectedKind: "svg", theme: "dark", dpr: 2 },
  { shapeCount: 2001, expectedKind: "canvas", theme: "dark", dpr: 1 },
])(
  "matches Rust hit geometry across 2000/2001 switch ($shapeCount -> $expectedKind, $theme @ ${dpr}x)",
  ({ shapeCount, expectedKind, theme, dpr }) => {
    vi.stubGlobal("devicePixelRatio", dpr);
    document.documentElement.dataset.mode = theme;
    const selected: string[] = [];
    const vis = buildConformanceDrawing(shapeCount);
    const element = buildVisualization(vis, (part) => selected.push(part));
    mounted.push(element);
    document.body.append(element);

    const rendered = element.querySelector<HTMLElement>("[data-visualization]");
    expect(rendered?.dataset.visualization).toBe(expectedKind);

    const target =
      expectedKind === "canvas" ? element.querySelector("canvas") : element.querySelector("svg");
    if (!target) throw new Error(`missing ${expectedKind} target`);
    const rect = target.getBoundingClientRect();
    const scaleX = rect.width / vis.width;
    const scaleY = rect.height / vis.height;

    const clickAt = (dx: number, dy: number) => {
      const clientX = rect.left + dx * scaleX;
      const clientY = rect.top + dy * scaleY;
      if (expectedKind === "canvas") {
        target.dispatchEvent(new MouseEvent("click", { clientX, clientY, bubbles: true }));
      } else {
        const hitEl = document.elementFromPoint(clientX, clientY);
        hitEl?.dispatchEvent(new MouseEvent("click", { clientX, clientY, bubbles: true }));
      }
    };

    // Non-overlapping corner of translated group rect at (30..70, 40..70)
    clickAt(35, 45);
    // Reverse-paint-order overlapping rect at (45..70, 45..70) wins over group rect underneath
    clickAt(55, 55);
    // Transparent hit target at (100..140, 20..60)
    clickAt(120, 40);
    // 1px stroke hit target at y=100 (canvas widens to >= 6px; click directly on line for SVG+Canvas parity)
    clickAt(80, 100);
    // Scaled 4x4 Image at (160..200, 20..60)
    clickAt(185, 35);

    expect(selected).toEqual(["group[0]", "overlap[0]", "overlay[0]", "line[0]", "grid"]);

    // Verify image hover tooltip reports exact (col, row) = (2, 1)
    const imgClientX = rect.left + 185 * scaleX;
    const imgClientY = rect.top + 35 * scaleY;
    const hoverTarget =
      expectedKind === "canvas" ? target : document.elementFromPoint(imgClientX, imgClientY);
    hoverTarget?.dispatchEvent(
      new MouseEvent("mousemove", { clientX: imgClientX, clientY: imgClientY, bubbles: true }),
    );
    expect(element.textContent).toContain("grid: column 2, row 1");
  },
);
