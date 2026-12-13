import { createSignal, onSettled } from "solid-js";

import { isRecord } from "../api";
import { toast } from "../ui/Toast";
import { type Presence, type SessionStatus, STATUSES } from "./protocol";
import {
  type ConnectionState,
  type DebuggerTransport,
  LocalWsTransport,
  localSocketUrl,
} from "./transport";

export interface Connection {
  transport: () => DebuggerTransport | null;
  state: () => ConnectionState;
  status: () => SessionStatus;
  presence: () => Presence | null;
}

const STATUS_EVENTS: Record<string, SessionStatus> = {
  stopped: "stopped",
  continued: "running",
  process: "running",
  exited: "ended",
  terminated: "ended",
  "microscope/sessionEnded": "idle",
};

/** The session's status after an event, or undefined when the event does not change it. */
export function statusAfter(event: string, body: unknown): SessionStatus | undefined {
  if (event === "microscope/status") {
    const next = isRecord(body) ? body.status : undefined;
    return typeof next === "string" && STATUSES.has(next) ? (next as SessionStatus) : undefined;
  }
  return event === "process" && isCoreDump(body) ? undefined : STATUS_EVENTS[event];
}

/** A core dump's process event: its program can be read but never runs. */
export const isCoreDump = (process: unknown) =>
  typeof process === "object" &&
  process !== null &&
  (process as { coreDump?: unknown }).coreDump === true;

/** Logs the wire to the console when `localStorage.microscopeWire` is set, in dev builds. */
function wireLogger(): ((direction: "->" | "<-", message: string) => void) | undefined {
  if (!import.meta.env.DEV || localStorage.getItem("microscopeWire") === null) {
    return;
  }
  // oxlint-disable-next-line no-console -- the wire logger writes to the console on purpose
  return (direction: "->" | "<-", message: string) => console.debug(direction, message);
}

interface Setters {
  setState: (state: ConnectionState) => void;
  setStatus: (status: SessionStatus) => void;
  setPresence: (presence: Presence | null) => void;
}

/** Keeps a connection's signals in step with its transport. */
function watch(transport: DebuggerTransport, to: Setters): void {
  transport.onState((next) => {
    to.setState(next);
    to.setPresence(transport.presence());
    if (next.kind === "open") {
      to.setStatus(next.hello.status);
    }
  });
  transport.onEvent((event, body) => {
    const next = statusAfter(event, body);
    if (next !== undefined) {
      to.setStatus(next);
    }
    if (event === "microscope/presence") {
      const now = transport.presence();
      to.setPresence(now);
      const self = transport.state();
      if (now && !(self.kind === "open" && now.client === self.hello.client)) {
        toast({ message: now.notice, tone: "info" });
      }
    }
    if (event === "microscope/notice" && typeof body === "object" && body !== null) {
      const { message } = body as { message?: unknown };
      toast({ message: String(message), tone: "err" });
    }
  });
}

/**
 * Connects to the local `microscope web` session while the calling component is mounted, and
 * keeps the connection's state, the session's status, and who else is here as signals.
 */
export function useLocalConnection(role: "control" | "view" | null): Connection {
  const [transport, setTransport] = createSignal<DebuggerTransport | null>(null);
  const [state, setState] = createSignal<ConnectionState>({ kind: "connecting" });
  const [status, setStatus] = createSignal<SessionStatus>("idle");
  const [presence, setPresence] = createSignal<Presence | null>(null);
  const setters = { setState, setStatus, setPresence };

  onSettled(() => {
    // The server refuses a socket without the cookie a link sets, and a browser cannot see why,
    // so say so now rather than retry a connection that can never succeed.
    if (role === null) {
      setState({
        kind: "closed",
        reason: "This page has no access to the session. Open the link microscope web printed.",
      });
      return;
    }
    const log = wireLogger();
    const local = new LocalWsTransport({
      url: localSocketUrl(window.location),
      ...(log ? { log } : {}),
    });
    watch(local, setters);
    setTransport(local);
    return () => local.close();
  });

  return { transport, state, status, presence };
}
