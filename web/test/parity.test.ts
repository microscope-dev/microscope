import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import * as path from "node:path";

import { beforeAll, describe, expect, test } from "vitest";

import { createEngine, type Engine, EngineError } from "../src/profiler/engine/engine";

const fixtures = path.join(import.meta.dirname, "fixtures", "captures");
const wasm = path.join(import.meta.dirname, "..", "generated", "microscope.wasm");

interface Case {
  file: string;
  method: string;
  params: Record<string, unknown>;
  json: string;
  jsonLength: number;
  binary: string;
  binaryLength: number;
}

/** Written by crates/microscope-wasm/tests/parity.rs from native CaptureView answers. */
const { cases } = JSON.parse(await readFile(path.join(fixtures, "parity.json"), "utf8")) as {
  cases: Case[];
};
const files = [...new Set(cases.map((each) => each.file))];
const sha = (bytes: Uint8Array) => createHash("sha256").update(bytes).digest("hex");

let engine: Engine;

beforeAll(async () => {
  engine = await createEngine(await readFile(wasm));
  for (const [slot, file] of files.entries()) {
    engine.open(slot, { id: file, name: file }, await readFile(path.join(fixtures, file)));
  }
});

describe("the wasm engine answers exactly as native microscope-data", () => {
  test.each(
    cases.map((each) => [`${each.file} ${each.method} ${JSON.stringify(each.params)}`, each]),
  )("%s", (_, each) => {
    const answer = engine.query(files.indexOf(each.file), each.method, each.params);
    expect(answer.json.byteLength).toBe(each.jsonLength);
    expect(answer.binary.byteLength).toBe(each.binaryLength);
    expect(sha(answer.json)).toBe(each.json);
    expect(sha(answer.binary)).toBe(each.binary);
  });
});

describe("the wasm engine fails cleanly", () => {
  test("on a file that is not a capture", () => {
    const bytes = new TextEncoder().encode("not a capture at all");
    expect(() => engine.open(40, { id: "junk", name: "junk" }, bytes)).toThrow(
      new EngineError("failed", "the file is not a microscope capture"),
    );
  });

  test("on a capture cut short before its first chunk", async () => {
    const whole = await readFile(path.join(fixtures, "shop-base.usprof"));
    expect(() => engine.open(41, { id: "cut", name: "cut" }, whole.subarray(0, 64))).toThrow(
      EngineError,
    );
  });

  test("on an unknown method, and keeps answering after", () => {
    expect(() => engine.query(0, "nope", {})).toThrow(/unknown profile method/u);
    expect(engine.query(0, "profile", {}).json.byteLength).toBeGreaterThan(2);
  });
});
