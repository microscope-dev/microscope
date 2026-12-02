import * as fc from "fast-check";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  encodeCancel,
  encodeRequest,
  parseBinaryFrame,
  parsePresence,
  parseServerMessage,
} from "../src/debugger/protocol";
import {
  type ConnectionState,
  DebuggerError,
  LocalWsTransport,
  type LocalWsOptions,
  type SocketLike,
} from "../src/debugger/transport";
import contract from "./fixtures/debugger-protocol.json" with { type: "json" };

/** Stands in for a browser WebSocket; the test plays the server. */
class FakeSocket implements SocketLike {
  binaryType: BinaryType = "blob";
  readyState = 0;
  readonly sent: unknown[] = [];
  #message: ((event: MessageEvent) => void) | null = null;
  #close: (() => void) | null = null;

  addEventListener(type: "message" | "close", listener: (event: MessageEvent) => void) {
    if (type === "message") {
      this.#message = listener;
    } else {
      this.#close = () => listener({} as MessageEvent);
    }
  }

  send(data: string) {
    this.sent.push(JSON.parse(data));
  }

  close() {
    this.drop();
  }

  accept(hello: unknown = contract.server.hello) {
    this.readyState = 1;
    this.text(hello);
  }

  text(message: unknown) {
    this.#message?.({ data: JSON.stringify(message) } as MessageEvent);
  }

  binary(id: number, bytes: readonly number[]) {
    const frame = new Uint8Array(4 + bytes.length);
    new DataView(frame.buffer).setUint32(0, id, true);
    frame.set(bytes, 4);
    this.#message?.({ data: frame.buffer } as MessageEvent);
  }

  drop() {
    if (this.readyState !== 3) {
      this.readyState = 3;
      this.#close?.();
    }
  }

  requests() {
    return this.sent as { type: string; id: number; command: string; arguments: unknown }[];
  }
}

function connect(options: Partial<LocalWsOptions> = {}) {
  const sockets: FakeSocket[] = [];
  const states: ConnectionState[] = [];
  const transport = new LocalWsTransport({
    url: "ws://local/api/ws",
    connect: () => {
      const socket = new FakeSocket();
      sockets.push(socket);
      return socket;
    },
    ...options,
  });
  transport.onState((state) => states.push(state));
  const socket = () => sockets.at(-1) as FakeSocket;
  return { transport, sockets, socket, states };
}

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("the protocol contract shared with src/web/hub.rs", () => {
  test("every frame the server sends is read as what it is", () => {
    const { server } = contract;
    expect(parseServerMessage(JSON.stringify(server.hello))).toEqual({
      type: "hello",
      hello: {
        client: 3,
        role: "control",
        version: "0.1.0",
        capabilities: { supportsReadMemoryRequest: true },
        status: "stopped",
        stop: { reason: "breakpoint", threadId: 1 },
        process: server.hello.process,
        breakpoints: server.hello.breakpoints,
        links: server.hello.links,
      },
    });
    expect(parseServerMessage(JSON.stringify(server.viewerHello))).toMatchObject({
      hello: { role: "view", links: null, status: "idle", process: null, breakpoints: null },
    });
    expect(parseServerMessage(JSON.stringify(server.success))).toEqual({
      ...server.success,
      binary: null,
    });
    expect(parseServerMessage(JSON.stringify(server.successWithBytes))).toEqual(
      server.successWithBytes,
    );
    expect(parseServerMessage(JSON.stringify(server.failure))).toEqual(server.failure);
    expect(parseServerMessage(JSON.stringify(server.event))).toEqual(server.event);
    expect(parsePresence(server.presence.body)).toEqual(server.presence.body);

    const bytes = Uint8Array.from(contract.binaryFrame.hex.match(/../gu) ?? [], (pair) =>
      Number.parseInt(pair, 16),
    );
    const frame = parseBinaryFrame(bytes.buffer);
    expect(frame.id).toBe(contract.binaryFrame.id);
    expect([...frame.bytes]).toEqual([0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
  });

  test("what the page sends is exactly what the server reads", () => {
    const { request, cancel } = contract.page;
    expect(JSON.parse(encodeRequest(request.id, request.command, request.arguments))).toEqual(
      request,
    );
    expect(JSON.parse(encodeCancel(cancel.id))).toEqual(cancel);
  });

  test("anything else is refused with an Error, never a crash or a wrong guess", () => {
    for (const wrong of [
      { type: "response", id: -1, command: "x", success: true },
      { type: "response", id: 2 ** 32, command: "x", success: true },
      { type: "response", id: 1, command: "x", success: true, binary: 5 },
      { type: "response", id: 1, command: "x", success: false },
      { type: "hello", client: 1, role: "admin", version: "", status: "idle", links: null },
      { type: "hello", client: 1, role: "view", version: "", status: "idle", links: "x" },
      { type: "event" },
      { type: "nope" },
      [],
    ]) {
      expect(() => parseServerMessage(JSON.stringify(wrong)), JSON.stringify(wrong)).toThrow(Error);
    }
    expect(() => parseBinaryFrame(new ArrayBuffer(3))).toThrow(/no request id/u);

    fc.assert(
      fc.property(fc.json(), (text) => {
        try {
          parseServerMessage(text);
        } catch (error) {
          expect(error).toBeInstanceOf(Error);
        }
      }),
    );
  });
});

describe("LocalWsTransport", () => {
  test("bytes find their own request whichever frame comes first", async () => {
    // Each request's response and bytes arrive in a random order among all the others'.
    await fc.assert(
      fc.asyncProperty(
        fc.array(fc.uint8Array({ maxLength: 6 }), { minLength: 1, maxLength: 6 }),
        fc.func(fc.integer()),
        async (payloads, order) => {
          const { transport, socket } = connect();
          socket().accept();
          const replies = payloads.map((_, index) => transport.request("readMemory", { index }));
          const sent = socket().requests();
          const frames = sent.flatMap((request, index) => [
            { kind: "text" as const, id: request.id, index },
            { kind: "bytes" as const, id: request.id, index },
          ]);
          frames.sort((a, b) => order(a.kind, a.id) - order(b.kind, b.id));
          for (const frame of frames) {
            if (frame.kind === "text") {
              socket().text({
                type: "response",
                id: frame.id,
                command: "readMemory",
                success: true,
                body: { index: frame.index },
                binary: "data",
              });
            } else {
              socket().binary(frame.id, [...(payloads[frame.index] as Uint8Array)]);
            }
          }
          const answered = await Promise.all(replies);
          answered.forEach((reply, index) => {
            expect(reply.body).toEqual({ index });
            expect([...(reply.bytes ?? [])]).toEqual([...(payloads[index] as Uint8Array)]);
          });
          transport.close();
        },
      ),
    );
  });

  test("answers without bytes, failures, and stray frames", async () => {
    const { transport, socket } = connect();
    socket().accept();
    const threads = transport.request("threads");
    const evaluate = transport.request("evaluate", { expression: "1 +" });
    const [first, second] = socket().requests();
    expect(first).toEqual({ type: "request", id: 1, command: "threads", arguments: {} });

    // Answers for requests no one sent are ignored.
    socket().binary(99, [1]);
    socket().text({ type: "response", id: 99, command: "x", success: true, body: {} });
    socket().text({ ...contract.server.failure, id: second?.id });
    socket().text({ ...contract.server.success, id: first?.id });

    await expect(threads).resolves.toEqual({
      body: contract.server.success.body,
      bytes: null,
    });
    const failed = await evaluate.catch((error: unknown) => error);
    expect(failed).toBeInstanceOf(DebuggerError);
    expect(failed).toMatchObject({
      code: "notStopped",
      message: contract.server.failure.message,
    });
  });

  test("a request with no answer times out, and its late answer is ignored", async () => {
    const { transport, socket } = connect({ timeoutMs: 1_000 });
    socket().accept();
    const slow = transport.request("stackTrace").catch((error: unknown) => error);
    const quick = transport.request("threads", {}, { timeoutMs: 5_000 });
    vi.advanceTimersByTime(1_000);
    expect(await slow).toMatchObject({ code: "timeout" });
    expect(socket().requests().at(-1)).toEqual({ type: "cancel", id: 1 });

    socket().text({ ...contract.server.success, id: 1 });
    socket().text({ ...contract.server.success, id: 2 });
    await expect(quick).resolves.toMatchObject({ bytes: null });
  });

  test("an aborted request is cancelled on the server and rejected at once", async () => {
    const { transport, socket } = connect();
    socket().accept();
    const controller = new AbortController();
    const request = transport
      .request("disassemble", {}, { signal: controller.signal })
      .catch((error: unknown) => error);
    controller.abort();
    expect(await request).toMatchObject({ code: "cancelled" });
    expect(socket().requests().at(-1)).toEqual({ type: "cancel", id: 1 });

    const already = transport.request("threads", {}, { signal: controller.signal });
    await expect(already).rejects.toMatchObject({ code: "cancelled" });
    expect(socket().requests()).toHaveLength(2);
  });

  test("a dropped connection fails what was in flight and reconnects with backoff", async () => {
    const { transport, sockets, socket, states } = connect({
      initialDelayMs: 100,
      maxDelayMs: 300,
      maxAttempts: 10,
    });
    expect(transport.state()).toEqual({ kind: "connecting" });
    socket().accept();
    expect(transport.state()).toMatchObject({ kind: "open", hello: { client: 3 } });

    const inFlight = transport.request("continue").catch((error: unknown) => error);
    socket().drop();
    expect(await inFlight).toMatchObject({ code: "disconnected" });
    await expect(transport.request("threads")).rejects.toMatchObject({ code: "disconnected" });

    // The server is still gone: each try waits twice as long, up to the cap.
    for (const delayMs of [100, 200, 300, 300]) {
      expect(transport.state()).toMatchObject({ kind: "reconnecting", delayMs });
      const before = sockets.length;
      vi.advanceTimersByTime(delayMs - 1);
      expect(sockets).toHaveLength(before);
      vi.advanceTimersByTime(1);
      expect(sockets).toHaveLength(before + 1);
      socket().drop();
    }

    // It comes back, and the backoff starts over.
    vi.advanceTimersByTime(300);
    socket().accept({ ...contract.server.hello, client: 9 });
    expect(transport.state()).toMatchObject({ kind: "open", hello: { client: 9 } });
    socket().drop();
    expect(transport.state()).toMatchObject({ kind: "reconnecting", attempt: 1, delayMs: 100 });
    expect(states.map((state) => state.kind)).toContain("open");
    transport.close();
    expect(transport.state()).toEqual({ kind: "closed", reason: "closed" });
    vi.advanceTimersByTime(10_000);
    expect(sockets).toHaveLength(6);
  });

  test("when the server is gone for good the page is told to start it again", () => {
    const { transport, sockets, socket } = connect({ initialDelayMs: 10, maxAttempts: 3 });
    socket().accept();
    socket().drop();
    for (let attempt = 0; attempt < 3; attempt += 1) {
      vi.runOnlyPendingTimers();
      socket().drop();
    }
    expect(sockets).toHaveLength(4);
    expect(transport.state()).toEqual({
      kind: "closed",
      reason: "microscope web stopped. Start it again, then reload this page.",
    });
    vi.runAllTimers();
    expect(sockets).toHaveLength(4);
  });

  test("events reach listeners, and presence is kept", () => {
    const { transport, socket } = connect();
    socket().accept();
    const heard: [string, unknown][] = [];
    const stop = transport.onEvent((event, body) => heard.push([event, body]));
    socket().text(contract.server.event);
    socket().text(contract.server.presence);
    expect(heard.map(([event]) => event)).toEqual(["stopped", "microscope/presence"]);
    expect(transport.presence()).toEqual(contract.server.presence.body);

    socket().text({ type: "mystery" });
    expect(heard.at(-1)?.[0]).toBe("microscope/notice");
    stop();
    socket().text(contract.server.event);
    expect(heard).toHaveLength(3);

    socket().drop();
    expect(transport.presence()).toBeNull();
  });

  test("the wire logger sees every frame both ways", async () => {
    const log: string[] = [];
    const { transport, socket } = connect({ log: (direction) => log.push(direction) });
    socket().accept();
    const reply = transport.request("readMemory");
    socket().binary(1, [7]);
    socket().text({ ...contract.server.successWithBytes, id: 1 });
    await reply;
    expect(log).toEqual(["<-", "->", "<-", "<-"]);
  });
});
