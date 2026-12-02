import { describe, expect, test } from "vitest";

import { base64, dumpRows, parseAddress, parseBytes, readAs } from "../src/debugger/memory";
import { complete, parseCompletions } from "../src/debugger/panes/Console";
import { createRecall, HISTORY, parseValue, plotNumber } from "../src/debugger/values";

describe("memory helpers", () => {
  test("little-endian bytes read as signed and unsigned", () => {
    const readings = Object.fromEntries(
      readAs([0xf7, 0xff, 0xff, 0xff]).map((r) => [r.as, r.text]),
    );
    expect(readings.u32).toBe("4294967287");
    expect(readings.i32).toBe("-9");
    expect(readings.hex).toBe("0xfffffff7");
  });

  test("an 8-byte read is a double, and text escapes what it cannot print", () => {
    const pi = [...new Uint8Array(new Float64Array([Math.PI]).buffer)];
    const readings = Object.fromEntries(readAs(pi).map((r) => [r.as, r.text]));
    expect(readings.f64).toBe(String(Math.PI));
    expect(readAs([0x41, 0x5c, 0x00, 0x22, 0x01])).toEqual([
      { as: "text", text: String.raw`"A\\\0\"\x01"` },
    ]);
  });

  test("bytes past a short read are unreadable, not zero", () => {
    const rows = dumpRows(0x1000n, Uint8Array.from([1, 2, 3]), 2);
    expect(rows[0]?.bytes.slice(0, 4)).toEqual([1, 2, 3, null]);
    expect(rows[1]?.address).toBe(0x1010n);
    expect(rows[1]?.bytes.every((each) => each === null)).toBe(true);
  });

  test("typed bytes and addresses", () => {
    expect(parseBytes("de ad\tBE ef")).toEqual([0xde, 0xad, 0xbe, 0xef]);
    expect(parseBytes("abc")).toBeNull();
    expect(parseBytes("zz")).toBeNull();
    expect(base64([0xde, 0xad, 0xbe, 0xef])).toBe("3q2+7w==");
    expect(parseAddress(" 0x7FFD10 ")).toBe(0x7ffd10n);
    expect(parseAddress("record")).toBeNull();
    expect(parseAddress("0x10000000000000000")).toBeNull();
  });
});

describe("value rows", () => {
  test("a DAP variable and an evaluate answer read the same way", () => {
    const variable = parseValue({
      name: "inner",
      value: "{<2 fields>}",
      type: "inner_record",
      variablesReference: 36,
      namedVariables: 2,
      evaluateName: "(*record).inner",
      memoryReference: "0x555555558010",
      presentationHint: { attributes: ["readOnly"] },
    });
    expect(variable).toMatchObject({ ref: 36, named: 2, indexed: null, readOnly: true });
    const answer = parseValue({ result: "-9", type: "int32_t", variablesReference: 0 }, "x");
    expect(answer).toMatchObject({ name: "x", value: "-9", ref: 0, readOnly: false });
  });

  test("plot reads decimal, negative hex, and floats, and nothing else", () => {
    expect(plotNumber("-7")).toBe(-7);
    expect(plotNumber("0x10")).toBe(16);
    expect(plotNumber("-0x10")).toBe(-16);
    expect(plotNumber("1.5e3")).toBe(1500);
    expect(plotNumber("{<2 fields>}")).toBeNull();
    expect(plotNumber("0x")).toBeNull();
  });

  test("a value is changed against the stop before, not the first time it is seen", () => {
    const recall = createRecall();
    expect(recall.note(1, "a", "1")).toBeUndefined();
    // Read twice at one stop: the second read must not count as a change.
    expect(recall.note(1, "a", "1")).toBeUndefined();
    expect(recall.note(2, "a", "2")).toBe("1");
    expect(recall.note(2, "a", "2")).toBe("1");
    // A tree hidden through stop 3 compares with what it last showed, at stop 2.
    expect(recall.note(4, "a", "3")).toBe("2");
    // A row the tree did not show at the stop before is not marked changed.
    expect(recall.note(4, "b", "1")).toBeUndefined();
    expect(recall.note(5, "c", "1")).toBeUndefined();
    expect(recall.note(6, "b", "2")).toBeUndefined();
    expect(recall.points("a")).toEqual([1, 2, 3]);
  });

  test("the plot keeps only the latest points", () => {
    const recall = createRecall();
    for (let stop = 1; stop <= HISTORY + 5; stop++) {
      recall.note(stop, "n", String(stop));
    }
    expect(recall.points("n")).toHaveLength(HISTORY);
    expect(recall.points("n").at(-1)).toBe(HISTORY + 5);
  });
});

describe("console completions", () => {
  test("a completion replaces only the word it was asked for", () => {
    const [pick] = parseCompletions({ targets: [{ label: "records", start: 6, length: 3 }] }, 9);
    expect(pick).toBeDefined();
    const done = complete("1 + *rec + 2", pick ?? { label: "", start: 0, length: 0 });
    expect(done).toEqual({ line: "1 + *records + 2", cursor: 12 });
  });
});
