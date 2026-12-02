import { assert } from "./assert";
import type { TypedArray, Value } from "./decode";

export interface InputRows {
  count: number;

  row(index: number): [string, string];

  cell(index: number): [string, string];
}

type Run =
  | { path: string; value: null | boolean | number | bigint | string }
  | { path: string; empty: "[]" | "{}" }
  | { path: string; array: TypedArray };

const NAME = /^[A-Za-z_$][\w$]*$/u;

/**
 * A renderer's inputs as path and value rows, for the table beside a drawing. Typed arrays stay
 * as they are and rows index into them by binary search over where each run starts, so a
 * megabyte of pixels costs no more than a few rows until they are shown.
 */
export function inputRows(inputs: Record<string, Value>): InputRows {
  const runs: Run[] = [];
  for (const [name, value] of Object.entries(inputs)) {
    collect(value, name, runs);
  }

  const starts: number[] = [];
  let count = 0;
  for (const run of runs) {
    starts.push(count);
    count += "array" in run ? run.array.length : 1;
  }
  const at = (index: number, quote: boolean): [string, string] => {
    assert(Number.isInteger(index), "row index is whole");
    assert(index >= 0 && index < count, "row index is within the rows");
    let low = 0;
    let high = runs.length - 1;
    while (low < high) {
      const middle = (low + high + 1) >> 1;
      if ((starts[middle] as number) <= index) {
        low = middle;
      } else {
        high = middle - 1;
      }
    }
    const run = runs[low] as Run;
    assert((starts[low] as number) <= index, "row's run starts at or before it");
    if ("array" in run) {
      const offset = index - (starts[low] as number);
      assert(offset < run.array.length, "row lies within its run's array");
      const value = run.array[offset] as number | bigint;
      return [
        `${run.path}[${offset}]`,
        run.array instanceof Float32Array ? float32(value as number) : text(value),
      ];
    }
    assert(index === starts[low], "a single value's row is its run's start");
    if ("empty" in run) {
      return [run.path, run.empty];
    }
    const { value } = run;
    return [
      run.path,
      typeof value === "string" ? (quote ? JSON.stringify(value) : value) : text(value),
    ];
  };
  return {
    count,
    row: (index) => at(index, true),
    cell: (index) => at(index, false),
  };
}

function text(value: null | boolean | number | bigint): string {
  if (typeof value === "number" && Object.is(value, -0)) {
    return "-0";
  }
  return String(value);
}

/** The shortest decimal that reads back as the same f32, so 0.1f shows as 0.1, not 0.10000000149011612. */
function float32(value: number): string {
  if (Number.isFinite(value) && !Object.is(value, -0)) {
    for (let digits = 1; digits <= 9; digits++) {
      const shortest = Number(value.toPrecision(digits));
      if (Math.fround(shortest) === value) {
        return String(shortest);
      }
    }
    assert(false, "9 digits round-trip every finite 32-bit float");
  }
  return text(value);
}

function collect(value: Value, path: string, runs: Run[]): void {
  if (ArrayBuffer.isView(value)) {
    runs.push(
      (value as TypedArray).length === 0
        ? { path, empty: "[]" }
        : { path, array: value as TypedArray },
    );
  } else if (Array.isArray(value)) {
    if (value.length === 0) {
      runs.push({ path, empty: "[]" });
    }
    value.forEach((item, index) => {
      collect(item, `${path}[${index}]`, runs);
    });
  } else if (typeof value === "object" && value !== null) {
    const members = Object.entries(value);
    if (members.length === 0) {
      runs.push({ path, empty: "{}" });
    }
    for (const [name, member] of members) {
      collect(
        member,
        NAME.test(name) ? `${path}.${name}` : `${path}[${JSON.stringify(name)}]`,
        runs,
      );
    }
  } else {
    runs.push({ path, value });
  }
}
