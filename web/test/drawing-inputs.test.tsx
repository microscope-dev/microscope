import { afterEach, describe, expect, it } from "vitest";

import { InputTable, MOST_INPUT_ROWS } from "../src/debugger/panes/Drawings";
import type { InputRows } from "../src/visualize/table";
import { cleanup, render } from "./render";

afterEach(cleanup);

describe("a drawing's inputs table", () => {
  it("lists the first inputs of tens of millions without making a row for each", () => {
    const count = 50_000_000;
    const at = (index: number): [string, string] => [`pixels[${index}]`, String(index % 256)];
    const rows: InputRows = { count, row: at, cell: at };
    const shown = render(() => <InputTable rows={rows} path="frame" />);
    const grid = shown.querySelector('[role="grid"]');
    expect(grid?.getAttribute("aria-rowcount")).toBe(String(MOST_INPUT_ROWS + 1));
    expect(shown.textContent).toContain("The first 100,000 of 50,000,000 inputs.");
  });
});
