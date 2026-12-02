/** Bytes per row of the hex view. */
export const ROW = 16;

/** The highest address plus one; nothing reads past it. */
export const END = 1n << 64n;

export const hex = (address: bigint) => `0x${address.toString(16)}`;

/** Reads an address typed as hex, or null when it is not one. */
export function parseAddress(text: string): bigint | null {
  const trimmed = text.trim();
  if (!/^0x[0-9a-f]{1,16}$/iu.test(trimmed)) {
    return null;
  }
  return BigInt(trimmed);
}

export const rowStart = (address: bigint) => address - (address % BigInt(ROW));

export interface DumpRow {
  address: bigint;
  /** Null where the bytes could not be read. */
  bytes: (number | null)[];
}

/** Lays bytes read at `start` out in rows; bytes past the end of `read` are unreadable. */
export function dumpRows(start: bigint, read: Uint8Array, rows: number): DumpRow[] {
  const out: DumpRow[] = [];
  for (let row = 0; row < rows; row++) {
    const address = start + BigInt(row * ROW);
    const bytes: (number | null)[] = [];
    for (let column = 0; column < ROW; column++) {
      const index = row * ROW + column;
      bytes.push(index < read.length ? (read[index] ?? null) : null);
    }
    out.push({ address, bytes });
  }
  return out;
}

export const printable = (byte: number | null) =>
  byte === null ? " " : byte >= 0x20 && byte < 0x7f ? String.fromCodePoint(byte) : ".";

export interface Reading {
  as: string;
  text: string;
}

/** What a run of little-endian bytes means as integers, floats, and text. */
export function readAs(bytes: readonly number[]): Reading[] {
  const readings: Reading[] = [];
  const width = bytes.length;
  if ([1, 2, 4, 8].includes(width)) {
    let unsigned = 0n;
    for (const [index, byte] of bytes.entries()) {
      unsigned |= BigInt(byte) << BigInt(index * 8);
    }
    const bits = width * 8;
    readings.push(
      { as: `u${bits}`, text: unsigned.toString() },
      { as: `i${bits}`, text: BigInt.asIntN(bits, unsigned).toString() },
      { as: "hex", text: `0x${unsigned.toString(16)}` },
    );
    const view = new DataView(Uint8Array.from(bytes).buffer);
    if (width === 4) {
      readings.push({ as: "f32", text: String(Number(view.getFloat32(0, true).toPrecision(7))) });
    } else if (width === 8) {
      readings.push({ as: "f64", text: String(view.getFloat64(0, true)) });
    }
  }
  readings.push({ as: "text", text: quoted(bytes) });
  return readings;
}

function quoted(bytes: readonly number[]): string {
  const escapes: Record<number, string> = {
    0: "\\0",
    9: "\\t",
    10: "\\n",
    13: "\\r",
    34: '\\"',
    92: "\\\\",
  };
  let text = "";
  for (const byte of bytes) {
    text +=
      escapes[byte] ??
      (byte >= 0x20 && byte < 0x7f
        ? String.fromCodePoint(byte)
        : `\\x${byte.toString(16).padStart(2, "0")}`);
  }
  return `"${text}"`;
}

export function base64(bytes: readonly number[]): string {
  // Spreading a long array into one call overflows the stack, so build the text a byte at a time.
  let text = "";
  for (const byte of bytes) {
    text += String.fromCodePoint(byte);
  }
  return btoa(text);
}

/** Bytes per readMemory ask: 1 KiB, which divides a 4 KiB page, so no ask spans two pages. */
export const BLOCK_BYTES = 1024;

/**
 * The first address the hex view shows for a target: `before` bytes back, on a block boundary.
 * A read stops at the first page it cannot read, so a block that started in an unmapped page
 * would hide the readable bytes after it.
 */
export function viewBase(target: bigint, before: number): bigint {
  const back = BigInt(before);
  const start = target > back ? target - back : 0n;
  return start - (start % BigInt(BLOCK_BYTES));
}

/** Reads bytes typed as hex pairs, spaces allowed: `de ad be ef`. Null when they are not. */
export function parseBytes(text: string): number[] | null {
  const compact = text.replaceAll(/\s+/gu, "");
  if (compact === "" || compact.length % 2 !== 0 || !/^[0-9a-f]+$/iu.test(compact)) {
    return null;
  }
  const out: number[] = [];
  for (let at = 0; at < compact.length; at += 2) {
    out.push(Number.parseInt(compact.slice(at, at + 2), 16));
  }
  return out;
}
