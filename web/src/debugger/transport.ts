import {
  DebuggerError,
  encodeCancel,
  encodeRequest,
  type Hello,
  parseBinaryFrame,
  parsePresence,
  parseServerMessage,
  type Presence,
  type ServerMessage,
} from "./protocol";

export { DebuggerError } from "./protocol";

/** A successful answer: its JSON body, and the bytes it carries when it carries any. */
export interface Reply {
  body: unknown;
  bytes: Uint8Array | null;
}

export type ConnectionState =
  | { kind: "connecting" }
  | { kind: "open"; hello: Hello }
  | { kind: "reconnecting"; attempt: number; delayMs: number }
  | { kind: "closed"; reason: string };

export interface RequestOptions {
  signal?: AbortSignal;
  /** Overrides the transport's timeout for one slow request, such as a launch. */
  timeoutMs?: number;
}

/**
 * How the debugger UI talks to a debug session. The local server and the cloud relay
 * (relay.ts) implement it, so panes never know which one they talk to.
 */
export interface DebuggerTransport {
  state(): ConnectionState;
  request(command: string, args?: unknown, options?: RequestOptions): Promise<Reply>;
  /** Hears every event; returns a function that stops listening. */
  onEvent(listener: (event: string, body: unknown) => void): () => void;
  onState(listener: (state: ConnectionState) => void): () => void;
  /** Who else has the session open, as of the last change. */
  presence(): Presence | null;
  close(): void;
}

/** The parts of the browser's WebSocket the transport uses, so tests can stand in for it. */
export interface SocketLike {
  binaryType: BinaryType;
  readonly readyState: number;
  addEventListener(type: "message", listener: (event: MessageEvent) => void): void;
  addEventListener(type: "close", listener: (event: { reason?: string }) => void): void;
  send(data: string): void;
  close(code?: number, reason?: string): void;
}

export interface LocalWsOptions {
  url: string;
  connect?: (url: string) => SocketLike;
  timeoutMs?: number;
  /** The first reconnect waits this long, and each next one twice as long, up to maxDelayMs. */
  initialDelayMs?: number;
  maxDelayMs?: number;
  /** Reconnects tried in a row before the transport gives up. */
  maxAttempts?: number;
  /** Sees every frame, for a developer watching the wire. */
  log?: (direction: "->" | "<-", message: string) => void;
  /**
   * Given why the server closed the socket, says why the session is over for good, or null to
   * reconnect. The local server never ends a page's socket on purpose, so by default it
   * reconnects.
   */
  ended?: (reason: string) => string | null;
  /** What the page says once reconnecting has failed maxAttempts times in a row. */
  gaveUp?: string;
}

const OPEN = 1;

interface Pending {
  command: string;
  resolve(reply: Reply): void;
  reject(error: DebuggerError): void;
  timer: ReturnType<typeof setTimeout>;
  /** The response, when it named bytes that have not arrived yet. */
  waiting: { body: unknown } | null;
  /** Bytes that arrived before their response. */
  bytes: Uint8Array | null;
  forget(): void;
}

/** The URL of the local server's socket, from the page's own address. */
export function localSocketUrl(location: Location): string {
  return `${location.protocol === "https:" ? "wss:" : "ws:"}//${location.host}/api/ws`;
}

/**
 * Talks to `microscope web` over its WebSocket. Requests sent while the socket is down fail at
 * once rather than wait, since a step or continue that runs late is worse than one that fails.
 */
export class LocalWsTransport implements DebuggerTransport {
  readonly #options: Required<Omit<LocalWsOptions, "log" | "ended">> &
    Pick<LocalWsOptions, "log" | "ended">;
  #socket: SocketLike | null = null;
  #state: ConnectionState = { kind: "connecting" };
  #presence: Presence | null = null;
  #pending = new Map<number, Pending>();
  #nextId = 1;
  #attempt = 0;
  #retry: ReturnType<typeof setTimeout> | null = null;
  #events = new Set<(event: string, body: unknown) => void>();
  #states = new Set<(state: ConnectionState) => void>();

  constructor(options: LocalWsOptions) {
    this.#options = {
      connect: (url) => new WebSocket(url),
      timeoutMs: 30_000,
      initialDelayMs: 250,
      maxDelayMs: 5_000,
      maxAttempts: 8,
      gaveUp: "microscope web stopped. Start it again, then reload this page.",
      ...options,
    };
    this.#open();
  }

  state(): ConnectionState {
    return this.#state;
  }

  presence(): Presence | null {
    return this.#presence;
  }

  onEvent(listener: (event: string, body: unknown) => void): () => void {
    this.#events.add(listener);
    return () => this.#events.delete(listener);
  }

  onState(listener: (state: ConnectionState) => void): () => void {
    this.#states.add(listener);
    return () => this.#states.delete(listener);
  }

  request(command: string, args: unknown = {}, options: RequestOptions = {}): Promise<Reply> {
    const socket = this.#socket;
    if (this.#state.kind !== "open" || socket === null || socket.readyState !== OPEN) {
      return Promise.reject(
        new DebuggerError("disconnected", `cannot send ${command}: not connected to microscope`),
      );
    }
    if (options.signal?.aborted) {
      return Promise.reject(new DebuggerError("cancelled", `${command} was cancelled`));
    }

    const id = this.#takeId();
    const message = encodeRequest(id, command, args);
    return new Promise<Reply>((resolve, reject) => {
      const abort = () => {
        this.#send(encodeCancel(id));
        this.#settle(id, new DebuggerError("cancelled", `${command} was cancelled`));
      };
      const timeoutMs = options.timeoutMs ?? this.#options.timeoutMs;
      const pending: Pending = {
        command,
        resolve,
        reject,
        waiting: null,
        bytes: null,
        timer: setTimeout(() => {
          this.#send(encodeCancel(id));
          this.#settle(
            id,
            new DebuggerError("timeout", `${command} had no answer after ${timeoutMs} ms`),
          );
        }, timeoutMs),
        forget: () => options.signal?.removeEventListener("abort", abort),
      };
      options.signal?.addEventListener("abort", abort, { once: true });
      this.#pending.set(id, pending);
      this.#send(message);
    });
  }

  close(): void {
    if (this.#retry !== null) {
      clearTimeout(this.#retry);
      this.#retry = null;
    }
    const socket = this.#socket;
    this.#socket = null;
    socket?.close(1000, "closed by the page");
    this.#failAll("closed", "the connection to microscope was closed");
    this.#setState({ kind: "closed", reason: "closed" });
  }

  /** Ids wrap at 2^32, skipping any still waiting for an answer. */
  #takeId(): number {
    while (this.#pending.has(this.#nextId)) {
      this.#nextId = this.#nextId === 0xffff_ffff ? 1 : this.#nextId + 1;
    }
    const id = this.#nextId;
    this.#nextId = id === 0xffff_ffff ? 1 : id + 1;
    return id;
  }

  #open(): void {
    const socket = this.#options.connect(this.#options.url);
    socket.binaryType = "arraybuffer";
    this.#socket = socket;
    socket.addEventListener("message", (event) => {
      if (this.#socket === socket) {
        this.#receive(event.data);
      }
    });
    // A failed connection also closes, so errors are handled here.
    socket.addEventListener("close", (event) => {
      if (this.#socket === socket) {
        this.#lost(event.reason ?? "");
      }
    });
  }

  #lost(why: string): void {
    this.#socket = null;
    this.#presence = null;
    this.#failAll("disconnected", "the connection to microscope was lost");
    const over = this.#options.ended?.(why) ?? null;
    if (over !== null) {
      this.#setState({ kind: "closed", reason: over });
      return;
    }
    if (this.#attempt >= this.#options.maxAttempts) {
      this.#setState({ kind: "closed", reason: this.#options.gaveUp });
      return;
    }
    const delayMs = Math.min(
      this.#options.initialDelayMs * 2 ** this.#attempt,
      this.#options.maxDelayMs,
    );
    this.#attempt += 1;
    this.#setState({ kind: "reconnecting", attempt: this.#attempt, delayMs });
    this.#retry = setTimeout(() => {
      this.#retry = null;
      this.#open();
    }, delayMs);
  }

  #receive(data: unknown): void {
    if (data instanceof ArrayBuffer) {
      this.#options.log?.("<-", `binary ${data.byteLength} bytes`);
      let frame: { id: number; bytes: Uint8Array };
      try {
        frame = parseBinaryFrame(data);
      } catch {
        return;
      }
      const pending = this.#pending.get(frame.id);
      // Bytes for a request no one waits on any longer are dropped.
      if (pending === undefined) {
        return;
      }
      if (pending.waiting === null) {
        pending.bytes = frame.bytes;
      } else {
        this.#finish(frame.id, { body: pending.waiting.body, bytes: frame.bytes });
      }
      return;
    }
    if (typeof data !== "string") {
      return;
    }

    this.#options.log?.("<-", data);
    let message: ServerMessage;
    try {
      message = parseServerMessage(data);
    } catch (error) {
      this.#emit("microscope/notice", {
        level: "error",
        message: `microscope sent a message this page cannot read: ${String(error)}`,
      });
      return;
    }

    switch (message.type) {
      case "hello":
        this.#attempt = 0;
        this.#setState({ kind: "open", hello: message.hello });
        return;
      case "event":
        if (message.event === "microscope/presence") {
          this.#presence = parsePresence(message.body) ?? this.#presence;
        }
        this.#emit(message.event, message.body);
        return;
      case "response": {
        const pending = this.#pending.get(message.id);
        if (pending === undefined) {
          return;
        }
        if (!message.success) {
          this.#settle(message.id, new DebuggerError(message.error, message.message));
        } else if (message.binary === null) {
          this.#finish(message.id, { body: message.body, bytes: null });
        } else if (pending.bytes === null) {
          pending.waiting = { body: message.body };
        } else {
          this.#finish(message.id, { body: message.body, bytes: pending.bytes });
        }
      }
    }
  }

  #finish(id: number, reply: Reply): void {
    const pending = this.#take(id);
    pending?.resolve(reply);
  }

  #settle(id: number, error: DebuggerError): void {
    const pending = this.#take(id);
    pending?.reject(error);
  }

  #take(id: number): Pending | undefined {
    const pending = this.#pending.get(id);
    if (pending !== undefined) {
      this.#pending.delete(id);
      clearTimeout(pending.timer);
      pending.forget();
    }
    return pending;
  }

  #failAll(code: string, message: string): void {
    for (const id of this.#pending.keys()) {
      this.#settle(id, new DebuggerError(code, message));
    }
  }

  #send(message: string): void {
    if (this.#socket?.readyState === OPEN) {
      this.#options.log?.("->", message);
      this.#socket.send(message);
    }
  }

  #emit(event: string, body: unknown): void {
    for (const listener of this.#events) {
      listener(event, body);
    }
  }

  #setState(state: ConnectionState): void {
    this.#state = state;
    for (const listener of this.#states) {
      listener(state);
    }
  }
}
