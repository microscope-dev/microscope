/**
 * Reads services' columnar answers (services/src/server/query/columns.rs): an 8-byte magic, a
 * u32 header length, a JSON header, then 8-byte aligned little-endian columns. Columns become
 * typed arrays over the response's own buffer, so nothing is parsed number by number.
 */
import { isRecord } from "../api";

export const COLUMNS_TYPE = "application/x-microscope-columns";

const MAGIC = "MSCOLS01";

export type Column = Float64Array | Uint32Array | BigInt64Array;

export interface Columnar {
  /** The JSON answer without its columns. */
  header: Record<string, unknown>;
  columns: Map<string, Column>;
}

const WIDTH = { f64: 8, u32: 4, i64: 8 } as const;

/** Decodes one answer. Throws on anything malformed, so a bad answer never renders. */
export function decodeColumns(buffer: ArrayBuffer): Columnar {
  const bytes = new Uint8Array(buffer);
  if (bytes.length < 12 || String.fromCodePoint(...bytes.subarray(0, 8)) !== MAGIC) {
    throw new Error("not a columnar answer");
  }
  const view = new DataView(buffer);
  const headerLength = view.getUint32(8, true);
  const headerEnd = 12 + headerLength;
  if (headerEnd > bytes.length) {
    throw new Error("the columnar header runs past the answer");
  }
  const header = JSON.parse(new TextDecoder().decode(bytes.subarray(12, headerEnd))) as unknown;
  if (!isRecord(header) || !Array.isArray(header.columns)) {
    throw new Error("the columnar header has no columns");
  }
  const described = header.columns as unknown[];
  delete header.columns;

  const columns = new Map<string, Column>();
  let at = Math.ceil(headerEnd / 8) * 8;
  for (const each of described) {
    if (
      !isRecord(each) ||
      typeof each.name !== "string" ||
      !(each.type === "f64" || each.type === "u32" || each.type === "i64") ||
      typeof each.len !== "number" ||
      !Number.isSafeInteger(each.len) ||
      each.len < 0
    ) {
      throw new Error("a column is described wrong");
    }
    const size = each.len * WIDTH[each.type];
    if (at + size > bytes.length || at % 8 !== 0) {
      throw new Error(`column ${each.name} runs past the answer`);
    }
    // Views share the buffer; services writes little-endian, as every browser runs.
    const column =
      each.type === "f64"
        ? new Float64Array(buffer, at, each.len)
        : each.type === "u32"
          ? new Uint32Array(buffer, at, each.len)
          : new BigInt64Array(buffer, at, each.len);
    columns.set(each.name, column);
    at += Math.ceil(size / 8) * 8;
  }
  if (at !== bytes.length) {
    throw new Error(`${bytes.length - at} bytes follow the last column`);
  }
  return { header, columns };
}
