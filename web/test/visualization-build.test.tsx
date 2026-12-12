import { afterEach, describe, expect, it } from "vitest";

import { buildVisualization } from "../src/visualize/draw";
import { buildSvg } from "../src/visualize/svg";
import { closeImages, type Visualization, validate } from "../src/visualize/visualization";

const shown: HTMLElement[] = [];

afterEach(() => {
  for (const element of shown.splice(0)) {
    element.remove();
  }
});

function show(visualization: unknown, selected: string[] = []): HTMLElement {
  const holder = buildVisualization(validate(visualization) as Visualization, (path) =>
    selected.push(path),
  );
  holder.style.width = "fit-content";
  document.body.append(holder);
  shown.push(holder);
  return holder;
}

/** Sends a mouse event at visualization coordinates (x, y). */
function point(target: Element, width: number, x: number, y: number, type = "mousemove"): void {
  const box = target.getBoundingClientRect();
  const scale = box.width / width;
  target.dispatchEvent(
    new MouseEvent(type, {
      bubbles: true,
      clientX: box.left + x * scale,
      clientY: box.top + y * scale,
    }),
  );
}

const tip = (holder: HTMLElement) => holder.querySelector<HTMLElement>("[role=tooltip]");
const canvasOf = (holder: HTMLElement) =>
  holder.querySelector<HTMLCanvasElement>("canvas[data-visualization=canvas]");

/** 2,500 cells: past the SVG limit, so it is drawn on a canvas. */
function grid(extra: unknown[] = []) {
  const shapes: unknown[] = [];
  for (let index = 0; index < 2_500; index++) {
    shapes.push({
      type: "rect",
      x: (index % 50) * 4,
      y: Math.floor(index / 50) * 4,
      width: 4,
      height: 4,
      fill: index % 2 === 0 ? "#ff0000" : "#0000ff",
      title: `cell ${index}`,
      select: `[${index}]`,
    });
  }
  return { type: "visualization", width: 300, height: 200, shapes: [...shapes, ...extra] };
}

function pixel(canvas: HTMLCanvasElement, x: number, y: number): number[] {
  const scale = canvas.width / 300;
  const data = canvas
    .getContext("2d")
    ?.getImageData(Math.floor(x * scale), Math.floor(y * scale), 1, 1).data;
  return [...(data ?? [])];
}

describe("a visualization", () => {
  it("is SVG up to 2,000 shapes and a canvas past that", () => {
    const small = show({
      type: "visualization",
      width: 10,
      height: 10,
      shapes: Array.from({ length: 2_000 }, () => ({
        type: "rect",
        x: 0,
        y: 0,
        width: 1,
        height: 1,
      })),
    });
    expect(small.querySelector("svg[data-visualization=svg]")).not.toBeNull();
    expect(canvasOf(small)).toBeNull();
    const large = show(grid());
    expect(large.querySelector("svg")).toBeNull();
    expect(canvasOf(large)).not.toBeNull();
  });

  it("paints a canvas as the SVG would, groups and all, at the screen's pixel ratio", () => {
    const holder = show(
      grid([
        {
          type: "group",
          x: 220,
          y: 20,
          scale: 2,
          fill: "#00ff00",
          shapes: [{ type: "rect", x: 0, y: 0, width: 10, height: 10 }],
        },
        { type: "circle", x: 260, y: 150, r: 10, fill: "#ff00ff", opacity: 0.5 },
        { type: "line", x1: 220, y1: 100, x2: 290, y2: 100, stroke: "#000000", strokeWidth: 4 },
      ]),
    );
    const canvas = canvasOf(holder) as HTMLCanvasElement;
    expect(canvas.width).toBe(Math.round(300 * Math.max(1, window.devicePixelRatio)));
    expect(pixel(canvas, 2, 2)).toEqual([255, 0, 0, 255]);
    expect(pixel(canvas, 6, 2)).toEqual([0, 0, 255, 255]);
    expect(pixel(canvas, 235, 35)).toEqual([0, 255, 0, 255]);
    expect(pixel(canvas, 245, 45)).toEqual([0, 0, 0, 0]);
    const [r, g, b, a] = pixel(canvas, 260, 150);
    expect([r, g, b]).toEqual([255, 0, 255]);
    expect(a).toBeGreaterThan(120);
    expect(a).toBeLessThan(135);
    expect(pixel(canvas, 250, 100)).toEqual([0, 0, 0, 255]);
  });

  it("names a canvas shape on hover and selects it on click", () => {
    const selected: string[] = [];
    const holder = show(grid(), selected);
    const canvas = canvasOf(holder) as HTMLCanvasElement;

    point(canvas, 300, 6, 6);
    expect(tip(holder)?.hidden).toBe(false);
    expect(tip(holder)?.textContent).toBe("cell 51");
    expect(canvas.style.cursor).toBe("pointer");
    point(canvas, 300, 6, 6, "click");
    expect(selected).toEqual(["[51]"]);

    point(canvas, 300, 250, 190);
    expect(tip(holder)?.hidden).toBe(true);
    point(canvas, 300, 250, 190, "click");
    expect(selected).toEqual(["[51]"]);
  });

  it("finds the shape painted last where shapes overlap, as people see it", () => {
    const selected: string[] = [];
    const holder = show(
      grid([
        { type: "rect", x: 220, y: 20, width: 40, height: 40, fill: "#00ff00", select: "under" },
        {
          type: "group",
          x: 230,
          y: 30,
          shapes: [
            { type: "circle", x: 10, y: 10, r: 10, fill: "#ff00ff", title: "over", select: "over" },
          ],
        },
      ]),
      selected,
    );
    const canvas = canvasOf(holder) as HTMLCanvasElement;
    point(canvas, 300, 240, 40, "click");
    point(canvas, 300, 222, 22, "click");
    expect(selected).toEqual(["over", "under"]);
  });

  it("draws text as text and selects SVG shapes by click, Enter, and Space", () => {
    const selected: string[] = [];
    const visualization = validate({
      type: "visualization",
      width: 80,
      height: 40,
      caption: "Black to move",
      shapes: [
        {
          type: "rect",
          x: 0,
          y: 0,
          width: 40,
          height: 40,
          fill: "#f0d9b5",
          title: "e4: White Pawn",
          select: "mailbox[28]",
        },
        { type: "text", x: 20, y: 20, text: "<img src=x onerror=alert(1)>" },
      ],
    });
    const svg = buildSvg(visualization, (path) => selected.push(path));
    document.body.append(svg);
    try {
      expect(svg.getAttribute("aria-label")).toBe("Black to move");
      // Its squares are buttons, which an image may not hold.
      expect(svg.getAttribute("role")).toBe("group");
      expect(svg.querySelector("img")).toBeNull();
      expect(svg.querySelector("text")?.textContent).toBe("<img src=x onerror=alert(1)>");
      const square = svg.querySelector("rect");
      expect(square?.querySelector("title")?.textContent).toBe("e4: White Pawn");
      square?.dispatchEvent(new MouseEvent("click"));
      square?.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter" }));
      const space = new KeyboardEvent("keydown", { key: " ", cancelable: true });
      square?.dispatchEvent(space);
      expect(space.defaultPrevented).toBe(true);
      expect(selected).toEqual(["mailbox[28]", "mailbox[28]", "mailbox[28]"]);
    } finally {
      svg.remove();
    }
  });

  it("frees the images of a visualization it refused", async () => {
    const rendered = await createImageBitmap(new ImageData(1, 1));
    const image = { type: "image", x: 0, y: 0, width: 1, height: 1, rendered };
    const looping: unknown[] = [{ type: "group", shapes: [] }, image];
    (looping[0] as { shapes: unknown[] }).shapes = looping;
    const refused = { type: "visualization", width: 1, height: 1, shapes: looping };
    expect(() => validate(refused)).toThrow("groups nest more than 32 deep");
    closeImages(refused);
    expect(rendered.width).toBe(0);
  });
});
