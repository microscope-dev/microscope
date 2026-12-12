import { readFile } from "node:fs/promises";
import * as path from "node:path";

import { afterAll, beforeAll, expect, test, vi } from "vitest";

import { parseDashboard } from "../src/dashboards/validate";
import cases from "../src/dashboards/validation.json";

beforeAll(async () => {
  const wasm = await readFile(path.join(import.meta.dirname, "..", "generated", "microscope.wasm"));
  vi.stubGlobal("fetch", () => Promise.resolve(new Response(wasm)));
});
afterAll(() => vi.unstubAllGlobals());

test.each(cases)("dashboard case $#", async ({ file, error }) => {
  const parsed = parseDashboard(JSON.stringify(file));
  if (error === null) {
    await expect(parsed).resolves.toStrictEqual(file);
  } else {
    await expect(parsed).rejects.toThrow(`${error}: `);
  }
});

test("reject malformed JSON without losing the validator", async () => {
  await expect(parseDashboard("{")).rejects.toThrow("EOF");
  await expect(parseDashboard("{}")).rejects.toThrow("/version:");
});
