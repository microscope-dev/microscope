/**
 * Captures uploaded to services. One opens in the browser's engine when it fits the browser's
 * memory; a bigger one stays on services, which answers the same queries over HTTP.
 */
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

/**
 * Starts opening a cloud capture: downloads it for the browser when it fits, otherwise leaves
 * it on services. `server` forces services, as a link with engine=server asks.
 */
export async function openCloud(id: string, server: boolean): Promise<Opened> {
  if (!server) {
    const controller = new AbortController();
    const response = await fetch(`/api/captures/${encodeURIComponent(id)}/download`, {
      credentials: "same-origin",
      signal: controller.signal,
    });
    if (!response.ok) {
      throw await refusal(response);
    }
    const size = Number(response.headers.get("content-length") ?? Number.NaN);
    const budget = browserBudget(deviceMemory());
    if (!(size > budget)) {
      const name = dispositionName(response.headers.get("content-disposition"), `capture ${id}`);
      // The first open reads this response; reopening, as Compare with does, downloads again,
      // since the engine took the first copy.
      let first: Promise<ArrayBuffer> | null = response.arrayBuffer();
      const bytes = async () => {
        const now = first;
        first = null;
        if (now) {
          return now;
        }
        const again = await fetch(`/api/captures/${encodeURIComponent(id)}/download`, {
          credentials: "same-origin",
        });
        if (!again.ok) {
          throw await refusal(again);
        }
        return again.arrayBuffer();
      };
      return { where: "browser", input: { name, bytes } };
    }
    controller.abort();
    return {
      where: "server",
      capture: await serverCapture(id, size),
      reason: `This capture is ${Math.round(size / MB)} MB, more than this browser can hold, so microscope.dev answers its queries.`,
    };
  }
  return {
    where: "server",
    capture: await serverCapture(id, null),
    reason: "microscope.dev answers this capture's queries, as the link asks.",
  };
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
