import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { decode as decodeQuery, encode } from "../src/url";
import { cardsFor, offersOf, partPath } from "../src/visualize/cards";
import { decode, DecodeError, readDraw } from "../src/visualize/decode";
import { pins } from "../src/visualize/pins";
import { inputRows } from "../src/visualize/table";

const renderer = { name: "heatmap", origin: "built-in", digest: "d1" };

/** A frame as the server sends it: numbers start on 8-byte boundaries. */
function frame(...parts: Uint8Array[]): Uint8Array {
  const out: number[] = [];
  for (const part of parts) {
    while (out.length % 8 !== 0) {
      out.push(0);
    }
    out.push(...part);
  }
  return new Uint8Array(out);
}

describe("the drawing decoder", () => {
  test("reads every kind of datum, with numbers and bytes from the frame", () => {
    const floats = new Float64Array([1.5, -2, Number.NaN]);
    const bytes = frame(new Uint8Array(floats.buffer), new Uint8Array([7, 8, 9]));
    const reply = readDraw(
      {
        renderer,
        offered: true,
        problem: null,
        inputs: [
          {
            name: "all",
            path: "self.all",
            value: {
              t: "record",
              members: [
                ["b", { t: "bool", b: true }],
                ["i", { t: "int", i: -3 }],
                ["big", { t: "big", big: "18446744073709551615" }],
                ["f", { t: "float", f: "-Infinity" }],
                ["nan", { t: "float", f: "NaN" }],
                ["s", { t: "text", s: "hi" }],
                ["e", { t: "enum", name: "Red", value: { t: "int", i: 1 } }],
                ["none", { t: "sum", variant: "None", value: null }],
                ["some", { t: "sum", variant: "Some", value: { t: "int", i: 2 } }],
                ["list", { t: "list", items: [{ t: "null" }] }],
                [
                  "map",
                  {
                    t: "entries",
                    entries: [
                      [
                        { t: "text", s: "k" },
                        { t: "int", i: 1 },
                      ],
                    ],
                  },
                ],
                ["xs", { t: "numbers", kind: "f64", offset: 0, count: 3 }],
                ["raw", { t: "bytes", offset: 24, length: 3 }],
                ["__proto__", { t: "int", i: 5 }],
              ],
            },
          },
        ],
      },
      bytes,
    );
    expect(reply.kind).toBe("inputs");
    if (reply.kind !== "inputs") {
      return;
    }
    expect(reply.paths).toEqual({ all: "self.all" });
    const all = reply.inputs.all as Record<string, unknown>;
    expect(all.b).toBe(true);
    expect(all.big).toBe(18_446_744_073_709_551_615n);
    expect(all.f).toBe(Number.NEGATIVE_INFINITY);
    expect(Number.isNaN(all.nan)).toBe(true);
    expect(all.e).toEqual({ name: "Red", value: 1 });
    expect(all.none).toEqual({ variant: "None" });
    expect(all.some).toEqual({ variant: "Some", value: 2 });
    expect(all.map).toEqual([["k", 1]]);
    expect([...(all.xs as Float64Array)]).toEqual([1.5, -2, Number.NaN]);
    expect([...(all.raw as Uint8Array)]).toEqual([7, 8, 9]);
    // Copied out, so it neither shares nor keeps the frame.
    expect((all.raw as Uint8Array).buffer).not.toBe(bytes.buffer);
    expect(Object.getOwnPropertyDescriptor(all, "__proto__")?.value).toBe(5);
    expect(Object.getPrototypeOf(all)).toBe(Object.prototype);
  });

  test("names the input whose numbers lie past the frame", () => {
    const body = {
      renderer,
      inputs: [
        { name: "cells", path: null, value: { t: "numbers", kind: "u8", offset: 4, count: 8 } },
      ],
    };
    expect(() => readDraw(body, new Uint8Array(10))).toThrow(
      /^cells: 8 u8 numbers at byte 4 lie past the 10 sent$/u,
    );
  });

  test("says what the server could not draw", () => {
    expect(
      readDraw({ renderer, inputs: null, problem: "`x`: unreadable" }, new Uint8Array()),
    ).toEqual({ kind: "problem", renderer, problem: "`x`: unreadable" });
  });

  test("refuses data that is not a datum without throwing anything else", () => {
    const bad: unknown[] = [
      null,
      "x",
      { t: "int", i: 1.5 },
      { t: "big", big: "1e9" },
      { t: "numbers", kind: "f16", offset: 0, count: 1 },
      { t: "numbers", kind: "u8", offset: -1, count: 1 },
      { t: "numbers", kind: "u32", offset: 0, count: 2 ** 60 },
      { t: "bytes", offset: 0, length: Number.NaN },
      { t: "record", members: [[1, { t: "null" }]] },
      { t: "entries", entries: [[{ t: "null" }]] },
      { t: "script" },
      Array.from({ length: 70 }).reduce((inner) => ({ t: "list", items: [inner] }), { t: "null" }),
    ];
    for (const datum of bad) {
      expect(() => decode(datum, new Uint8Array(8)), JSON.stringify(datum)).toThrow(DecodeError);
    }
  });

  test("never throws anything but a DecodeError on arbitrary JSON", () => {
    fc.assert(
      fc.property(fc.jsonValue(), fc.uint8Array({ maxLength: 64 }), (value, bytes) => {
        try {
          readDraw({ renderer, inputs: [{ name: "v", path: null, value }] }, bytes);
        } catch (error) {
          expect(error).toBeInstanceOf(DecodeError);
        }
      }),
    );
  });
});

describe("pins in the URL", () => {
  const schema = { draw: pins() };

  test("round-trip any expression and renderer", () => {
    const part = fc.string({
      unit: fc.oneof(
        fc.constantFrom(",", "~", "%", "&", "=", "(", ")", "[", "]", " "),
        fc.string({ unit: "binary", minLength: 1, maxLength: 1 }),
      ),
      minLength: 1,
    });
    fc.assert(
      fc.property(
        fc.uniqueArray(fc.record({ path: part, renderer: part }), {
          selector: (pin) => `${pin.path}\u0000${pin.renderer}`,
          maxLength: 5,
        }),
        (list) => {
          const search = encode(schema, { draw: list });
          expect(decodeQuery(schema, search).draw).toEqual(list);
        },
      ),
    );
  });

  test("read a link people write by hand, and ignore a broken one", () => {
    expect(decodeQuery(schema, "?draw=life~life,f(a%252C%20b)~line-plot").draw).toEqual([
      { path: "life", renderer: "life" },
      { path: "f(a, b)", renderer: "line-plot" },
    ]);
    expect(decodeQuery(schema, "?draw=life").draw).toEqual([]);
    expect(decodeQuery(schema, "?draw=a~b~c").draw).toEqual([]);
    expect(decodeQuery(schema, "?draw=a~b,a~b").draw).toEqual([{ path: "a", renderer: "b" }]);
  });
});

describe("drawing cards", () => {
  test("come from values with drawings, then pins those values do not cover", () => {
    const offers = offersOf({
      variables: [
        { name: "m", evaluateName: "m", microscopeDrawings: ["line-plot", "histogram"] },
        { name: "plain", evaluateName: "plain" },
        { name: "life", microscopeDrawings: ["life"] },
        { name: "odd", microscopeDrawings: [3, ""] },
      ],
    });
    expect(offers).toEqual([
      { path: "m", drawings: ["line-plot", "histogram"] },
      { path: "life", drawings: ["life"] },
    ]);
    const cards = cardsFor(offers, [
      { path: "m", renderer: "histogram" },
      { path: "m", renderer: "bits" },
      { path: "gone", renderer: "heatmap" },
    ]);
    expect(
      cards.map((card) => [card.key, card.offered !== null, card.pin?.renderer ?? null]),
    ).toEqual([
      ["m", true, "histogram"],
      ["life", true, null],
      ["m~bits", false, "bits"],
      ["gone~heatmap", false, "heatmap"],
    ]);
  });

  test("name a selected part from the drawn expression", () => {
    expect(partPath("life", "cells[20][31]")).toBe("life.cells[20][31]");
    expect(partPath("self.board", "[3]")).toBe("self.board[3]");
    expect(partPath("*p", "x")).toBe("(*p).x");
  });
});

describe("input rows", () => {
  test("list every value by path without copying typed arrays", () => {
    const rows = inputRows({
      cells: new Uint8Array([0, 1]),
      label: 'say "hi"',
      nested: { a: [true, null], "odd key": new Float32Array([0.1]) },
      empty: [],
    });
    const all = Array.from({ length: rows.count }, (_, at) => rows.row(at));
    expect(all).toEqual([
      ["cells[0]", "0"],
      ["cells[1]", "1"],
      ["label", '"say \\"hi\\""'],
      ["nested.a[0]", "true"],
      ["nested.a[1]", "null"],
      ['nested["odd key"][0]', "0.1"],
      ["empty", "[]"],
    ]);
    // The raw cell, for CSV, keeps text as it is.
    expect(rows.cell(2)).toEqual(["label", 'say "hi"']);
  });
});
