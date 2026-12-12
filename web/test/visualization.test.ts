import { describe, expect, it } from "vitest";

import {
  isPathData,
  MOST_SHAPES,
  type Visualization,
  validate,
} from "../src/visualize/visualization";

const visualization = (shapes: unknown[], extra: object = {}) => ({
  type: "visualization",
  width: 100,
  height: 50,
  shapes,
  ...extra,
});

describe("validate", () => {
  it("accepts every kind of shape with every property", () => {
    const shapes = [
      { type: "rect", x: 0, y: 0, width: 10, height: 10, radius: 2, fill: "#abc", title: "a" },
      { type: "circle", x: 5, y: 5, r: 3, stroke: "rgb(1 2 3 / 50%)", strokeWidth: 2 },
      { type: "line", x1: 0, y1: 0, x2: 1, y2: 1, dash: [2, 2], opacity: 0.5 },
      { type: "polyline", points: new Float64Array([0, 0, 1, 1]) },
      { type: "polygon", points: [0, 0, 1, 0, 1, 1], fill: "hsl(120deg, 50%, 50%)" },
      { type: "path", d: "M0 0L10,10 h-5 a5 5 0 0 1 5 5z", select: "mailbox[21].color" },
      {
        type: "text",
        x: 0,
        y: 0,
        text: "e4",
        size: 12,
        weight: 600,
        family: "mono",
        anchor: "middle",
        baseline: "central",
      },
      {
        type: "group",
        x: 1,
        y: 2,
        scale: 2,
        rotate: 45,
        shapes: [{ type: "circle", x: 0, y: 0, r: 1, fill: "rebeccapurple" }],
      },
      {
        type: "image",
        x: 0,
        y: 0,
        width: 4,
        height: 2,
        pixels: new Uint8ClampedArray(2 * 1 * 4),
        columns: 2,
        rows: 1,
        smooth: true,
      },
    ];
    const checked: Visualization = validate(visualization(shapes, { caption: "Black to move" }));
    expect(checked.shapes).toHaveLength(shapes.length);
  });

  const refused: [string, unknown, RegExp][] = [
    ["not a visualization", { type: "rect" }, /did not return microscope\.visualization/u],
    [
      "an unknown property",
      visualization([], { onload: "x" }),
      /`onload` is not one of its properties/u,
    ],
    [
      "a url( color",
      visualization([{ type: "rect", x: 0, y: 0, width: 1, height: 1, fill: "url(#x)" }]),
      /shape 0 \(rect\): `fill` is not a color/u,
    ],
    [
      "a color with a function inside",
      visualization([{ type: "circle", x: 0, y: 0, r: 1, fill: "rgb(var(--x), 0, 0)" }]),
      /`fill` is not a color/u,
    ],
    [
      "an unknown shape",
      visualization([{ type: "foreignObject", x: 0, y: 0 }]),
      /shape 0: "foreignObject" is not a shape/u,
    ],
    [
      "a script in an unknown property",
      visualization([{ type: "text", x: 0, y: 0, text: "a", onclick: "alert(1)" }]),
      /`onclick` is not one of its properties/u,
    ],
    [
      "NaN",
      visualization([{ type: "circle", x: Number.NaN, y: 0, r: 1 }]),
      /shape 0 \(circle\): `x` must be a finite number, not NaN/u,
    ],
    [
      "Infinity in points",
      visualization([{ type: "polyline", points: [0, 0, 1, Number.POSITIVE_INFINITY] }]),
      /`points\[3\]` must be a finite number/u,
    ],
    [
      "an odd number of coordinates",
      visualization([{ type: "polygon", points: [0, 0, 1] }]),
      /x, y pairs/u,
    ],
    [
      "a negative size",
      visualization([{ type: "rect", x: 0, y: 0, width: -1, height: 1 }]),
      /`width` must not be negative/u,
    ],
    [
      "path data with junk",
      visualization([{ type: "path", d: "M0 0 L10 10 url(#x)" }]),
      /`d` is not SVG path data/u,
    ],
    [
      "a missing property",
      visualization([{ type: "line", x1: 0, y1: 0, x2: 1 }]),
      /shape 0 \(line\): `y2` is missing/u,
    ],
    [
      "a __proto__ key",
      visualization([JSON.parse('{"type":"circle","x":0,"y":0,"r":1,"__proto__":{"fill":"red"}}')]),
      /`__proto__` is not one of its properties/u,
    ],
    [
      "a select that is an expression",
      visualization([{ type: "rect", x: 0, y: 0, width: 1, height: 1, select: "f(x)" }]),
      /`select` must be member names and indices/u,
    ],
    [
      "a select that assigns",
      visualization([{ type: "rect", x: 0, y: 0, width: 1, height: 1, select: "a = 1" }]),
      /`select` must be member names and indices/u,
    ],
    [
      "too much text",
      visualization([{ type: "text", x: 0, y: 0, text: "x".repeat(4097) }]),
      /longer than 4096 characters/u,
    ],
    [
      "too many shapes",
      visualization(
        Array.from({ length: MOST_SHAPES + 1 }, () => ({ type: "circle", x: 0, y: 0, r: 1 })),
      ),
      /more than 100000 shapes/u,
    ],
    [
      "groups nested too deep",
      visualization([
        Array.from({ length: 40 }).reduce<object>((inner) => ({ type: "group", shapes: [inner] }), {
          type: "circle",
          x: 0,
          y: 0,
          r: 1,
        }),
      ]),
      /nest more than 32 deep/u,
    ],
    [
      "pixels of the wrong size",
      visualization([
        {
          type: "image",
          x: 0,
          y: 0,
          width: 1,
          height: 1,
          pixels: new Uint8ClampedArray(3),
          columns: 1,
          rows: 1,
        },
      ]),
      /holds 3 bytes, not 4 for 1×1 RGBA pixels/u,
    ],
    [
      "pixels as an ordinary array",
      visualization([
        {
          type: "image",
          x: 0,
          y: 0,
          width: 1,
          height: 1,
          pixels: [0, 0, 0, 0],
          columns: 1,
          rows: 1,
        },
      ]),
      /`pixels` must be a Uint8ClampedArray/u,
    ],
    [
      "a shape that is not a plain object",
      visualization([new Date()]),
      /shape 0 is not a plain object/u,
    ],
    [
      "a nested shape's fault, named by its place",
      visualization([
        { type: "circle", x: 0, y: 0, r: 1 },
        { type: "group", shapes: [{ type: "text", x: 0, y: 0, text: 5 }] },
      ]),
      /shape 1 \(group\) › shape 0 \(text\): `text` must be a string, not 5/u,
    ],
    [
      "a width of 0",
      visualization([], { width: 0 }),
      /the visualization's width must be more than 0/u,
    ],
    [
      "a height too great to draw",
      visualization([], { height: 40_000 }),
      /the visualization's height must be at most 32768/u,
    ],
    // forEach skips holes, which then reach the builder as undefined.
    [
      "a sparse shapes array",
      visualization(Object.assign([], { length: 3 })),
      /shape 0 is not an object/u,
    ],
    [
      "a sparse dash",
      visualization([
        { type: "line", x1: 0, y1: 0, x2: 1, y2: 1, dash: Object.assign([], { length: 2 }) },
      ]),
      /`dash\[0\]` must be a finite number, not undefined/u,
    ],
    [
      "an image wider than a canvas can be",
      visualization([
        {
          type: "image",
          x: 0,
          y: 0,
          width: 1,
          height: 1,
          pixels: new Uint8ClampedArray(40_000 * 4),
          columns: 40_000,
          rows: 1,
        },
      ]),
      /`columns` must be at most 32768/u,
    ],
    [
      "more text in all than the page holds",
      visualization(
        Array.from({ length: 2_100 }, () => ({
          type: "circle",
          x: 0,
          y: 0,
          r: 1,
          title: "x".repeat(4_096),
        })),
      ),
      /holds more than 8388608 characters of text/u,
    ],
    [
      "an opacity over one",
      visualization([{ type: "circle", x: 0, y: 0, r: 1, opacity: 2 }]),
      /`opacity` must be from 0 to 1/u,
    ],
  ];
  for (const [name, value, message] of refused) {
    it(`refuses ${name}`, () => {
      expect(() => validate(value)).toThrow(message);
    });
  }

  it("keeps text as text, which the builder never parses", () => {
    const text = "<img src=x onerror=alert(1)>";
    const checked = validate(visualization([{ type: "text", x: 0, y: 0, text }]));
    expect(checked.shapes[0]).toMatchObject({ text });
  });
});

describe("path data", () => {
  it("accepts commands with whole repetitions of their numbers", () => {
    const refused = [
      "M0 0",
      "m1,2 3,4",
      "M0 0 C1 1 2 2 3 3 S4 4 5 5",
      "M0 0z",
      "M.5-1e3 1.5.5",
    ].filter((d) => !isPathData(d));
    expect(refused).toEqual([]);
  });

  it("refuses data that does not start with a move or breaks a command", () => {
    const accepted = ["L0 0", "M0", "M0 0 L1", "M0 0 Z 1", "M0 0 X1 1", "", "M0 0;"].filter((d) =>
      isPathData(d),
    );
    expect(accepted).toEqual([]);
  });
});
