import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { decode as decodeQuery, encode } from "../src/url";
import { cardsFor, offersOf, partPath } from "../src/visualize/cards";
import { DecodeError, readDraw } from "../src/visualize/decode";
import { pins } from "../src/visualize/pins";
import {
  decodeValue,
  encodeValue,
  rawVisualValue,
  visualEnum,
  visualMap,
} from "../src/visualize/protocol";
import { inputRows } from "../src/visualize/table";

const renderer = { name: "heatmap", origin: "built-in", digest: "d1" };

describe("the drawing decoder", () => {
  test("reads every microscope_visual_v1 value kind and preserves raw bytes for splicing", () => {
    const floats = new Float64Array([1.5, -2, Number.NaN]);
    const raw = new Uint8Array([7, 8, 9]);
    const record: Record<string, unknown> = {
      b: true,
      i: -3,
      big: 18_446_744_073_709_551_615n,
      wide: (1n << 127n) + 9n,
      f: Number.NEGATIVE_INFINITY,
      nan: Number.NaN,
      s: "hi",
      e: visualEnum("Red", 1),
      none: { variant: "None" },
      some: { variant: "Some", value: 2 },
      list: [null],
      map: visualMap([["k", 1]]),
      xs: floats,
      raw,
    };
    Object.defineProperty(record, "__proto__", {
      value: 5,
      enumerable: true,
      writable: true,
      configurable: true,
    });
    const bytes = encodeValue({ all: record });
    const reply = readDraw(
      {
        renderer,
        offered: true,
        problem: null,
        inputs: [{ name: "all", path: "self.all", pathOffset: 2 }],
      },
      bytes,
    );
    expect(reply.kind).toBe("inputs");
    if (reply.kind !== "inputs") {
      return;
    }
    expect(reply.paths).toEqual({ all: "self.all" });
    expect(reply.pathOffsets).toEqual({ all: 2 });
    expect(reply.rawInputs).toBe(bytes);
    expect(encodeValue({ input: rawVisualValue(reply.rawInputs) })).toEqual(
      encodeValue({ input: { all: record } }),
    );
    const all = reply.inputs.all as Record<string, unknown>;
    expect(all.b).toBe(true);
    expect(all.big).toBe(18_446_744_073_709_551_615n);
    expect(all.wide).toBe((1n << 127n) + 9n);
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

  test("refuses truncated or misaligned binary payloads with DecodeError", () => {
    const body = { renderer, inputs: [{ name: "cells", path: null }] };
    // Tag 9 (Array), kind 6 (Int32 = 4 bytes), length 3 (not a multiple of 4).
    expect(() =>
      readDraw(
        body,
        new Uint8Array([
          8, 1, 0, 0, 0, 5, 0, 0, 0, 99, 101, 108, 108, 115, 9, 6, 3, 0, 0, 0, 1, 2, 3,
        ]),
      ),
    ).toThrow(DecodeError);
    expect(() => readDraw(body, new Uint8Array())).toThrow(DecodeError);
    expect(() => readDraw(body, encodeValue({ other: 1 }))).toThrow(DecodeError);
  });

  test("says what the server could not draw", () => {
    expect(
      readDraw({ renderer, inputs: null, problem: "`x`: unreadable" }, new Uint8Array()),
    ).toEqual({ kind: "problem", renderer, problem: "`x`: unreadable" });
  });

  test("never throws anything but a DecodeError on arbitrary binary payloads", () => {
    fc.assert(
      fc.property(fc.uint8Array({ maxLength: 64 }), (bytes) => {
        try {
          readDraw({ renderer, inputs: [{ name: "v", path: null }] }, bytes);
        } catch (error) {
          expect(error).toBeInstanceOf(DecodeError);
        }
      }),
    );
  });

  test("decodeValue rejects trailing bytes and excessive nesting", () => {
    const encoded = encodeValue(1);
    const trailing = new Uint8Array(encoded.length + 1);
    trailing.set(encoded);
    expect(() => decodeValue(trailing)).toThrow(/trailing/u);
    const nested = new Uint8Array(70 * 5 + 1);
    for (let i = 0; i < 70; i++) {
      nested[i * 5] = 7;
      nested[i * 5 + 1] = 1;
    }
    expect(() => decodeValue(nested)).toThrow(/nest/u);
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
