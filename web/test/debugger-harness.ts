import { createRoot, createSignal, flush } from "solid-js";

import type { Connection } from "../src/debugger/connection";
import type { SessionStatus } from "../src/debugger/protocol";
import { createDebugSession } from "../src/debugger/session";
import type { ConnectionState, DebuggerTransport, Reply } from "../src/debugger/transport";

type OpenHello = Extract<ConnectionState, { kind: "open" }>["hello"];

export interface FakeConnectionOptions {
  status?: SessionStatus;
  stop?: OpenHello["stop"];
  bytes?: (command: string, args?: unknown) => Uint8Array | null;
}

/** Builds an in-memory `Connection` for debugger pane and session tests. */
export function fakeConnection(
  handler: (command: string, args?: unknown) => Reply["body"] | Promise<Reply["body"]>,
  options: FakeConnectionOptions = {},
) {
  const initialStatus = options.status ?? "loaded";
  const eventListeners = new Set<(event: string, body: unknown) => void>();
  const sent: { command: string; args: unknown }[] = [];
  const openState: ConnectionState = {
    kind: "open",
    hello: {
      client: 1,
      role: "control",
      version: "0.1.0",
      capabilities: null,
      status: initialStatus,
      stop: options.stop ?? null,
      process: null,
      breakpoints: null,
      links: null,
    },
  };
  const [status, setStatus] = createSignal<SessionStatus>(initialStatus);
  const transport: DebuggerTransport = {
    request: (command, args) => {
      sent.push({ command, args });
      return Promise.resolve(handler(command, args)).then((body) => ({
        body,
        bytes: options.bytes?.(command, args) ?? null,
      }));
    },
    onEvent: (listener) => {
      eventListeners.add(listener);
      return () => eventListeners.delete(listener);
    },
    onState: () => () => {},
    state: () => openState,
    presence: () => null,
    close: () => {},
  };
  const connection: Connection = {
    transport: () => transport,
    state: () => openState,
    status,
    presence: () => null,
  };
  const emit = (event: string, body: unknown, nextStatus?: SessionStatus) => {
    if (nextStatus !== undefined) {
      setStatus(nextStatus);
    } else if (event === "stopped") {
      setStatus("stopped");
    } else if (event === "continued") {
      setStatus("running");
    }
    for (const listener of eventListeners) {
      listener(event, body);
    }
  };
  return { connection, emit, sent, status, setStatus };
}

/** Creates a `DebugSession` backed by `fakeConnection` inside a Solid root. */
export function createTestSession(
  handler: (command: string, args?: unknown) => Reply["body"] | Promise<Reply["body"]>,
  options: FakeConnectionOptions = {},
) {
  const fake = fakeConnection(handler, options);
  let dispose = () => {};
  const session = createRoot((d) => {
    dispose = d;
    return createDebugSession(fake.connection);
  });
  flush();
  return { ...fake, session, dispose };
}
