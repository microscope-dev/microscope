import { isRecord } from "../api";
import { assert } from "./assert";

/**
 * Reads a `microscope/draw` answer (src/dap/draw.rs): each input is a JSON Datum, and bulk
 * numbers and bytes sit in the answer's binary frame, which data refer to by offset. Nothing
 * from the server is trusted: anything malformed is a DecodeError, never a crash.
 */
export type Value =
  | null
  | boolean
  | number
  | bigint
  | string
  | Value[]
  | TypedArray
  | { [member: string]: Value };

export type TypedArray =
  | Int8Array
  | Uint8Array
  | Int16Array
  | Uint16Array
  | Int32Array
  | Uint32Array
  | BigInt64Array
  | BigUint64Array
  | Float32Array
  | Float64Array;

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
      /** Where each input came from in the program, for select paths. */
      paths: Record<string, string | null>;
      /** Starting index offset for sliced array inputs, so item 0 of `pool[1..3]` maps to `pool[1]`. */
      pathOffsets: Record<string, number>;
    }
  | { kind: "problem"; renderer: RendererInfo; problem: string };

const ARRAYS = {
  i8: Int8Array,
  u8: Uint8Array,
  i16: Int16Array,
  u16: Uint16Array,
  i32: Int32Array,
  u32: Uint32Array,
  i64: BigInt64Array,
  u64: BigUint64Array,
  f32: Float32Array,
  f64: Float64Array,
} as const;

/** The server nests at most 16 deep; anything far past that is not its answer. */
const MOST_DEPTH = 64;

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
  const inputs: Record<string, Value> = {};
  const paths: Record<string, string | null> = {};
  const pathOffsets: Record<string, number> = {};
  for (const input of body.inputs) {
    if (!isRecord(input) || typeof input.name !== "string") {
      throw new DecodeError("an input has no name");
    }
    const { name } = input;
    try {
      inputs[name] = decode(input.value, bytes);
    } catch (error) {
      throw error instanceof DecodeError ? new DecodeError(`${name}: ${error.message}`) : error;
    }
    paths[name] = typeof input.path === "string" ? input.path : null;
    if (
      typeof input.pathOffset === "number" &&
      Number.isSafeInteger(input.pathOffset) &&
      input.pathOffset > 0
    ) {
      pathOffsets[name] = input.pathOffset;
    }
  }
  return { kind: "inputs", renderer, inputs, paths, pathOffsets };
}

function within(bytes: Uint8Array, offset: unknown, length: number, what: string): number {
  if (
    typeof offset !== "number" ||
    !Number.isSafeInteger(offset) ||
    !Number.isSafeInteger(length) ||
    offset < 0 ||
    length < 0 ||
    offset + length > bytes.length
  ) {
    throw new DecodeError(`${what} at byte ${String(offset)} lie past the ${bytes.length} sent`);
  }
  return offset;
}

const count = (value: unknown, what: string): number => {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw new DecodeError(`${what} is not a whole count`);
  }
  return value;
};

function pairs(value: unknown, what: string): [unknown, unknown][] {
  if (!Array.isArray(value)) {
    throw new DecodeError(`${what} are not a list`);
  }
  return value.map((pair) => {
    if (!Array.isArray(pair) || pair.length !== 2) {
      throw new DecodeError(`${what} are not pairs`);
    }
    return [pair[0], pair[1]];
  });
}

/**
 * Decodes one Datum. Number and byte slices are copied out of the frame, so typed arrays are
 * aligned and do not keep the whole frame alive.
 */
export function decode(datum: unknown, bytes: Uint8Array, depth = 0): Value {
  if (depth > MOST_DEPTH) {
    throw new DecodeError(`values nest more than ${MOST_DEPTH} deep`);
  }
  if (!isRecord(datum)) {
    throw new DecodeError("a value is not an object");
  }
  const inner = (value: unknown) => decode(value, bytes, depth + 1);
  switch (datum.t) {
    case "bool":
      if (typeof datum.b !== "boolean") {
        throw new DecodeError("a bool is not true or false");
      }
      return datum.b;
    case "int":
      if (typeof datum.i !== "number" || !Number.isSafeInteger(datum.i)) {
        throw new DecodeError("an int is not a safe integer");
      }
      return datum.i;
    case "big":
      if (typeof datum.big !== "string" || !/^-?\d{1,40}$/u.test(datum.big)) {
        throw new DecodeError("a big integer is not decimal digits");
      }
      return BigInt(datum.big);
    case "float":
      if (typeof datum.f !== "string") {
        throw new DecodeError("a float is not text");
      }
      return Number(datum.f);
    case "text":
      if (typeof datum.s !== "string") {
        throw new DecodeError("text is not a string");
      }
      return datum.s;
    case "enum":
      return {
        name: typeof datum.name === "string" ? datum.name : null,
        value: inner(datum.value),
      };
    case "sum":
      if (typeof datum.variant !== "string") {
        throw new DecodeError("a sum has no variant");
      }
      return datum.value === null || datum.value === undefined
        ? { variant: datum.variant }
        : { variant: datum.variant, value: inner(datum.value) };
    case "record": {
      const record: Record<string, Value> = {};
      for (const [name, member] of pairs(datum.members, "a record's members")) {
        if (typeof name !== "string") {
          throw new DecodeError("a record's member has no name");
        }
        // A member named __proto__ must be a member, not the prototype.
        Object.defineProperty(record, name, {
          value: inner(member),
          enumerable: true,
          writable: true,
          configurable: true,
        });
      }
      return record;
    }
    case "list":
      if (!Array.isArray(datum.items)) {
        throw new DecodeError("a list has no items");
      }
      return datum.items.map((item) => inner(item));
    case "entries":
      return pairs(datum.entries, "a map's entries").map(([key, value]) => [
        inner(key),
        inner(value),
      ]);
    case "numbers": {
      const kind = typeof datum.kind === "string" ? datum.kind : "";
      if (!Object.hasOwn(ARRAYS, kind)) {
        throw new DecodeError(`numbers of kind ${JSON.stringify(datum.kind)} are not known`);
      }
      const Kind = ARRAYS[kind as keyof typeof ARRAYS];
      const many = count(datum.count, `${String(datum.count)} ${kind} numbers`);
      const length = many * Kind.BYTES_PER_ELEMENT;
      const offset = within(bytes, datum.offset, length, `${many} ${kind} numbers`);
      const start = bytes.byteOffset + offset;
      const numbers = new Kind(bytes.buffer.slice(start, start + length) as ArrayBuffer);
      assert(numbers.length === many, "decoded numbers match their count");
      return numbers;
    }
    case "bytes": {
      const length = count(datum.length, "a byte length");
      const offset = within(bytes, datum.offset, length, `${length} bytes`);
      const copied = bytes.slice(offset, offset + length);
      assert(copied.length === length, "copied bytes match their length");
      return copied;
    }
    case "null":
      return null;
    default:
      throw new DecodeError(`a value of type ${JSON.stringify(datum.t)} is not known`);
  }
}
