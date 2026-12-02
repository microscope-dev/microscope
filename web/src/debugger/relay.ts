import type { Presence } from "./protocol";
import {
  type ConnectionState,
  type DebuggerTransport,
  type LocalWsOptions,
  LocalWsTransport,
  type Reply,
  type RequestOptions,
} from "./transport";

/** The relay socket for a remote session, from the page's own address. */
export function relaySocketUrl(location: Location, session: string): string {
  const scheme = location.protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${location.host}/api/debug/sessions/${encodeURIComponent(session)}/ws`;
}

/** What the page says when services ends a session, from the reason it gave. */
export const endedBecause = (reason: string) =>
  `The remote session ended: ${reason.trim().replace(/\.$/u, "")}.`;

/** Round trips kept for the shown time; the fastest of them is closest to the network's. */
const SAMPLES = 8;

/**
 * Talks to a debug session on a remote machine through services. The frames are the same as
 * the local server's; what differs is that services closes the socket with a reason when the
 * session ends, and every request crosses the network, so the transport keeps a round trip
 * time for the page to show.
 */
export class CloudRelayTransport implements DebuggerTransport {
  readonly #inner: LocalWsTransport;
  #since = performance.now();
  #samples: number[] = [];
  #rtts = new Set<(ms: number) => void>();

  constructor(options: Omit<LocalWsOptions, "ended" | "gaveUp">) {
    this.#inner = new LocalWsTransport({
      ...options,
      // services says why when it ends a session; a bare close is the network.
      ended: (reason) => (reason === "" ? null : endedBecause(reason)),
      gaveUp: "The connection to the remote machine was lost. Reload this page to try again.",
    });
    this.#inner.onState((state) => {
      if (state.kind === "open") {
        // The hello crossed services and the agent, so it is a round trip too.
        this.#sample(performance.now() - this.#since);
      } else if (state.kind === "reconnecting") {
        this.#since = performance.now() + state.delayMs;
      }
    });
  }

  /** The best recent round trip to the machine, in milliseconds. */
  rtt(): number | null {
    return this.#samples.length === 0 ? null : Math.min(...this.#samples);
  }

  onRtt(listener: (ms: number) => void): () => void {
    this.#rtts.add(listener);
    return () => this.#rtts.delete(listener);
  }

  state(): ConnectionState {
    return this.#inner.state();
  }

  async request(command: string, args?: unknown, options?: RequestOptions): Promise<Reply> {
    const start = performance.now();
    const reply = await this.#inner.request(command, args, options);
    this.#sample(performance.now() - start);
    return reply;
  }

  onEvent(listener: (event: string, body: unknown) => void): () => void {
    return this.#inner.onEvent(listener);
  }

  onState(listener: (state: ConnectionState) => void): () => void {
    return this.#inner.onState(listener);
  }

  presence(): Presence | null {
    return this.#inner.presence();
  }

  close(): void {
    this.#inner.close();
  }

  #sample(ms: number): void {
    this.#samples.push(Math.max(0, ms));
    if (this.#samples.length > SAMPLES) {
      this.#samples.shift();
    }
    const best = this.rtt();
    if (best !== null) {
      for (const listener of this.#rtts) {
        listener(best);
      }
    }
  }
}
