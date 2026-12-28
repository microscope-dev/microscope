import { describe, expect, it } from "vitest";

import { isPathData } from "../src/visualize/visualization";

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
