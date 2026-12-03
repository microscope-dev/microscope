/**
 * Captures uploaded to services. One opens in the browser's engine when it fits the browser's
 * memory; a bigger one stays on services, which answers the same queries over HTTP.
 */
import { reportUnauthorized } from "../api";
import type { Summary } from "./model";
import type { Capture, CaptureSource, Input, SourceAnswer } from "./source";

const MB = 1024 * 1024;

/**
 * The largest capture to open in the browser. The engine needs about 12 times a capture's
 * size in memory (120 MB for 10 MB), so a phone or small laptop gets a smaller budget.
 */
export function browserBudget(memoryGb?: number): number {
  return memoryGb !== undefined && memoryGb <= 4 ? 16 * MB : 64 * MB;
}

const deviceMemory = () => (navigator as { deviceMemory?: number }).deviceMemory;

/** What services said went wrong, from its JSON error or plain text. */
export async function reason(response: Response): Promise<string> {
  const text = await response.text();
  try {
    const body = JSON.parse(text) as { error?: unknown };
    if (typeof body.error === "string") {
      return body.error;
    }
  } catch {
    // Not JSON; the text is the reason.
  }
  return text || `HTTP ${response.status}`;
}

/** Why a capture cannot be opened, said for the person rather than the protocol. */
async function refusal(response: Response): Promise<Error> {
  if (response.status === 401) {
    reportUnauthorized();
    return new Error("Sign in to open this capture.");
  }
  if (response.status === 404) {
    return new Error("No capture has this link, or you cannot read its project.");
  }
  return new Error(await reason(response));
}

/** services' framed answer: a u32 LE JSON length, the JSON, then the binary columns. */
export function decodeFramed(bytes: Uint8Array): SourceAnswer<unknown> {
  if (bytes.byteLength < 4) {
    throw new Error("services sent a cut-short answer");
  }
  const length = new DataView(bytes.buffer, bytes.byteOffset, 4).getUint32(0, true);
  if (4 + length > bytes.byteLength) {
    throw new Error("services sent a cut-short answer");
  }
  return {
    value: JSON.parse(new TextDecoder().decode(bytes.subarray(4, 4 + length))) as unknown,
    binary: bytes.slice(4 + length),
  };
}

/** Answers a capture's queries with POST /api/captures/:id/query. */
export function serverSource(id: string): CaptureSource {
  return {
    query: async <T>(method: string, params: Record<string, unknown>) => {
      const response = await fetch(`/api/captures/${encodeURIComponent(id)}/query`, {
        method: "POST",
        credentials: "same-origin",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ method, params }),
      });
      if (!response.ok) {
        throw await refusal(response);
      }
      const bytes = new Uint8Array(await response.arrayBuffer());
      if (response.headers.get("content-type")?.startsWith("application/vnd.microscope.framed")) {
        return decodeFramed(bytes) as SourceAnswer<T>;
      }
      return {
        value: JSON.parse(new TextDecoder().decode(bytes)) as T,
        binary: new Uint8Array(),
      };
    },
  };
}

/** The file name in a download's Content-Disposition, or the fallback. */
export function dispositionName(header: string | null, fallback: string): string {
  const found = header ? /filename="([^"]+)"/u.exec(header) : null;
  return found?.[1] ?? fallback;
}

export type Opened =
  | { where: "browser"; input: Input }
  | { where: "server"; capture: Capture; reason: string };

/** A Content-Length as a byte count, or null when it is missing or not a number. */
export function declaredSize(header: string | null): number | null {
  return header !== null && /^\d+$/u.test(header.trim()) ? Number(header) : null;
}

/**
 * A response's body, or null once it passes `most` bytes. A proxy may drop or change
 * Content-Length, so the cap, not the header, keeps a big capture out of the tab's memory.
 */
export async function readCapped(response: Response, most: number): Promise<ArrayBuffer | null> {
  if (!response.body) {
    return new ArrayBuffer(0);
  }
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  let next = await reader.read();
  while (!next.done) {
    total += next.value.byteLength;
    if (total > most) {
      // oxlint-disable-next-line no-await-in-loop
      await reader.cancel();
      return null;
    }
    chunks.push(next.value);
    // Chunks arrive in order, so each read waits on the one before.
    // oxlint-disable-next-line no-await-in-loop
    next = await reader.read();
  }
  const bytes = new Uint8Array(total);
  let at = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, at);
    at += chunk.byteLength;
  }
  return bytes.buffer;
}

const tooBig = (size: number | null) =>
  size === null
    ? "This capture is more than this browser can hold, so microscope.dev answers its queries."
    : `This capture is ${Math.round(size / MB)} MB, more than this browser can hold, so microscope.dev answers its queries.`;

/**
 * Starts opening a cloud capture: downloads it for the browser when it fits, otherwise leaves
 * it on services. `server` forces services, as a link with engine=server asks. `signal` stops
 * the download when the page opens something else.
 */
export async function openCloud(
  id: string,
  server: boolean,
  signal: AbortSignal | null = null,
): Promise<Opened> {
  if (server) {
    return {
      where: "server",
      capture: await serverCapture(id, null),
      reason: "microscope.dev answers this capture's queries, as the link asks.",
    };
  }
  const url = `/api/captures/${encodeURIComponent(id)}/download`;
  const response = await fetch(url, { credentials: "same-origin", signal });
  if (!response.ok) {
    throw await refusal(response);
  }
  const size = declaredSize(response.headers.get("content-length"));
  const budget = browserBudget(deviceMemory());
  const first = size !== null && size > budget ? null : await readCapped(response, budget);
  if (!first) {
    await response.body?.cancel().catch(() => null);
    return { where: "server", capture: await serverCapture(id, size), reason: tooBig(size) };
  }
  const name = dispositionName(response.headers.get("content-disposition"), `capture ${id}`);
  // The first open takes this copy; reopening, as Compare with does, downloads again, since
  // the engine took the first.
  let kept: ArrayBuffer | null = first;
  const bytes = async () => {
    const now = kept;
    kept = null;
    if (now) {
      return now;
    }
    const again = await fetch(url, { credentials: "same-origin" });
    if (!again.ok) {
      throw await refusal(again);
    }
    const read = await readCapped(again, budget);
    if (!read) {
      throw new Error("This capture is now more than this browser can hold.");
    }
    return read;
  };
  return { where: "browser", input: { name, bytes } };
}

async function serverCapture(id: string, bytes: number | null): Promise<Capture> {
  const source = serverSource(id);
  const summary = await source.query<Summary>("profile", {});
  return {
    id: `cloud-${id}`,
    name: summary.value.name,
    file: { bytes, chunks: 0, truncated: false },
    summary: summary.value,
    source,
  };
}
