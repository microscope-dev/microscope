import { isRecord } from "../api";

/**
 * The messages `microscope web` sends a page over /api/ws (src/web/hub.rs). Requests are DAP
 * requests plus `microscope/` ones; a response that carries bulk bytes names the body field they
 * belong in as `binary`, and the bytes arrive in their own binary frame: the request id as a
 * little-endian u32, then the bytes.
 */
export type Role = "control" | "view";

export type SessionStatus = "idle" | "loaded" | "running" | "stopped" | "ended";

export interface Hello {
  sessionKey?: string;
  client: number;
  role: Role;
  version: string;
  capabilities: unknown;
  status: SessionStatus;
  /** The `stopped` event body when the program is stopped. */
  stop: unknown;
  /** The last `process` event body, or null before a program starts. */
  process: unknown;
  /** The breakpoint list a controller last published, or null. */
  breakpoints: unknown;
  /** Links to share, for a controller only. */
  links: { control: string; view: string } | null;
}

export type ServerMessage =
  | { type: "hello"; hello: Hello }
  | {
      type: "response";
      id: number;
      command: string;
      success: true;
      body: unknown;
      binary: string | null;
    }
  | {
      type: "response";
      id: number;
      command: string;
      success: false;
      error: string;
      message: string;
    }
  | { type: "event"; event: string; body: unknown };

/** Why a request failed. `code` is the server's, or one of the transport's own. */
export class DebuggerError extends Error {
  readonly code: string;

  constructor(code: string, message: string) {
    super(message);
    this.name = "DebuggerError";
    this.code = code;
  }
}

export interface PresencePage {
  client: number;
  role: Role;
}

export interface Presence {
  pages: PresencePage[];
  notice: string;
  /** The page the notice is about, if one. */
  client: number | null;
}

const ROLES: ReadonlySet<string> = new Set(["control", "view"]);
export const STATUSES: ReadonlySet<string> = new Set([
  "idle",
  "loaded",
  "running",
  "stopped",
  "ended",
]);

const isId = (value: unknown): value is number =>
  typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 0xffff_ffff;

function parseHello(message: Record<string, unknown>): Hello {
  const { links } = message;
  if (
    !isId(message.client) ||
    typeof message.role !== "string" ||
    !ROLES.has(message.role) ||
    typeof message.version !== "string" ||
    typeof message.status !== "string" ||
    !STATUSES.has(message.status) ||
    !(
      links === null ||
      (isRecord(links) && typeof links.control === "string" && typeof links.view === "string")
    )
  ) {
    throw new TypeError("the server's hello has an unexpected shape");
  }
  return {
    ...(typeof message.sessionKey === "string" ? { sessionKey: message.sessionKey } : {}),
    client: message.client,
    role: message.role as Role,
    version: message.version,
    capabilities: message.capabilities,
    status: message.status as SessionStatus,
    stop: message.stop,
    process: message.process ?? null,
    breakpoints: message.breakpoints ?? null,
    links: links === null ? null : { control: links.control as string, view: links.view as string },
  };
}

/** Reads one text frame. Throws on anything the protocol does not allow. */
export function parseServerMessage(text: string): ServerMessage {
  const message: unknown = JSON.parse(text);
  if (!isRecord(message)) {
    throw new TypeError("a server message is not a JSON object");
  }
  switch (message.type) {
    case "hello":
      return { type: "hello", hello: parseHello(message) };
    case "event":
      if (typeof message.event !== "string") {
        throw new TypeError("an event has no name");
      }
      return { type: "event", event: message.event, body: message.body };
    case "response": {
      if (!isId(message.id) || typeof message.command !== "string") {
        throw new TypeError("a response has no id or command");
      }
      if (message.success === true) {
        const binary = message.binary ?? null;
        if (binary !== null && typeof binary !== "string") {
          throw new TypeError("a response names its bytes with something other than a field");
        }
        return {
          type: "response",
          id: message.id,
          command: message.command,
          success: true,
          body: message.body,
          binary,
        };
      }
      if (
        message.success !== false ||
        typeof message.error !== "string" ||
        typeof message.message !== "string"
      ) {
        throw new TypeError("a failed response has no error or message");
      }
      return {
        type: "response",
        id: message.id,
        command: message.command,
        success: false,
        error: message.error,
        message: message.message,
      };
    }
    default:
      throw new TypeError(`unknown server message type ${String(message.type)}`);
  }
}

/** Splits a binary frame into the request id it answers and its bytes. */
export function parseBinaryFrame(frame: ArrayBuffer): { id: number; bytes: Uint8Array } {
  if (frame.byteLength < 4) {
    throw new TypeError(`a binary frame of ${frame.byteLength} bytes has no request id`);
  }
  return { id: new DataView(frame).getUint32(0, true), bytes: new Uint8Array(frame, 4) };
}

export function encodeRequest(id: number, command: string, args: unknown): string {
  return JSON.stringify({ type: "request", id, command, arguments: args ?? {} });
}

export function encodeCancel(id: number): string {
  return JSON.stringify({ type: "cancel", id });
}

export function parsePresence(body: unknown): Presence | null {
  if (
    !isRecord(body) ||
    !Array.isArray(body.pages) ||
    typeof body.notice !== "string" ||
    !(body.client === null || isId(body.client))
  ) {
    return null;
  }
  const pages: PresencePage[] = [];
  for (const page of body.pages) {
    if (!isRecord(page) || !isId(page.client) || !ROLES.has(String(page.role))) {
      return null;
    }
    pages.push({ client: page.client, role: page.role as Role });
  }
  return { pages, notice: body.notice, client: body.client };
}
