import { describe, expect, test } from "vitest";

import { ago, enrollCommand, parseTags } from "../src/machines/api";

describe("parseTags", () => {
  test("reads pairs split by commas, trimming around each part", () => {
    expect(parseTags(" team=payments ,cluster = eu1,, ")).toEqual({
      tags: { team: "payments", cluster: "eu1" },
    });
    expect(parseTags("")).toEqual({ tags: {} });
    // A value may hold an equals sign; only the first one splits.
    expect(parseTags("query=a=b")).toEqual({ tags: { query: "a=b" } });
  });

  test("refuses what services would, before a key is made", () => {
    for (const bad of ["team", "=payments", "team=", "team = "]) {
      expect(parseTags(bad), bad).toHaveProperty("error");
    }
    expect(parseTags("environment=prod")).toEqual({
      error: "Pick the environment above instead of as a tag.",
    });
  });
});

test("the enroll command quotes the URL for the shell", () => {
  expect(enrollCommand("https://mse_abc@microscope.example")).toBe(
    "MICROSCOPE_ENROLL='https://mse_abc@microscope.example' microscope agent run",
  );
});

test("ago rounds down to the largest unit", () => {
  const now = 1_000_000_000_000;
  expect(ago(now / 1000, now)).toBe("just now");
  expect(ago(now / 1000 - 30, now)).toBe("30 seconds ago");
  expect(ago(now / 1000 - 61, now)).toBe("1 minute ago");
  expect(ago(now / 1000 - 7_300, now)).toBe("2 hours ago");
  expect(ago(now / 1000 - 3 * 86_400, now)).toBe("3 days ago");
  // A clock a little ahead of services' never says "in the future".
  expect(ago(now / 1000 + 10, now)).toBe("just now");
});
