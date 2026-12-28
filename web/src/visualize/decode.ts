import { isRecord } from "../api";
import { decodeValue, type VisualTypedArray, type VisualValue } from "./protocol";

/**
 * Reads a `microscope/draw` answer (`crates/microscope-cli/src/dap/draw.rs`):
 * lightweight JSON metadata (`renderer`, `problem`, input paths/offsets) paired
 * with a `microscope_visual_v1` binary record in the `"data"` frame.
 */
export type Value = VisualValue;
export type TypedArray = VisualTypedArray;

export class DecodeError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "DecodeError";
  }
}

export interface RendererInfo {
  name: string;
  /** "built-in", or the file the renderer came from. */
  origin: string;
  digest: string;
}

export type DrawReply =
  | {
      kind: "inputs";
      renderer: RendererInfo;
      inputs: Record<string, Value>;
      /** Pre-encoded `microscope_visual_v1` record bytes, spliced directly into guest draws. */
      rawInputs: Uint8Array;
      /** Where each input came from in the program, for select paths. */
      paths: Record<string, string | null>;
      /** Starting index offset for sliced array inputs, so item 0 of `pool[1..3]` maps to `pool[1]`. */
      pathOffsets: Record<string, number>;
    }
  | { kind: "problem"; renderer: RendererInfo; problem: string };

export function readRenderer(value: unknown): RendererInfo {
  if (
    !isRecord(value) ||
    typeof value.name !== "string" ||
    typeof value.origin !== "string" ||
    typeof value.digest !== "string"
  ) {
    throw new DecodeError("the answer names no renderer");
  }
  return { name: value.name, origin: value.origin, digest: value.digest };
}

export function readDraw(body: unknown, bytes: Uint8Array): DrawReply {
  if (!isRecord(body)) {
    throw new DecodeError("the drawing's answer is not an object");
  }
  const renderer = readRenderer(body.renderer);
  if (typeof body.problem === "string") {
    return { kind: "problem", renderer, problem: body.problem };
  }
  if (!Array.isArray(body.inputs)) {
    throw new DecodeError("the drawing's answer has no inputs");
  }
  let decoded: Value;
  try {
    decoded = decodeValue(bytes);
  } catch (error) {
    throw new DecodeError(error instanceof Error ? error.message : String(error));
  }
  if (!isRecord(decoded) || Array.isArray(decoded) || ArrayBuffer.isView(decoded)) {
    throw new DecodeError("the drawing's binary inputs are not a record");
  }
  const inputs: Record<string, Value> = {};
  const paths: Record<string, string | null> = {};
  const pathOffsets: Record<string, number> = {};
  for (const input of body.inputs) {
    if (!isRecord(input) || typeof input.name !== "string") {
      throw new DecodeError("an input has no name");
    }
    const { name } = input;
    if (!Object.hasOwn(decoded, name)) {
      throw new DecodeError(`input \`${name}\` is missing from the binary payload`);
    }
    Object.defineProperty(inputs, name, {
      value: (decoded as Record<string, Value>)[name] as Value,
      enumerable: true,
      writable: true,
      configurable: true,
    });
    paths[name] = typeof input.path === "string" ? input.path : null;
    if (
      typeof input.pathOffset === "number" &&
      Number.isSafeInteger(input.pathOffset) &&
      input.pathOffset > 0
    ) {
      pathOffsets[name] = input.pathOffset;
    }
  }
  return { kind: "inputs", renderer, inputs, rawInputs: bytes, paths, pathOffsets };
}
