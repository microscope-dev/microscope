import * as fc from "fast-check";
import { createEffect, createRoot, createSignal, flush } from "solid-js";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { type Connection, statusAfter } from "../src/debugger/connection";
import {
  encodeCancel,
  encodeRequest,
  parseBinaryFrame,
  parsePresence,
  parseServerMessage,
  type SessionStatus,
} from "../src/debugger/protocol";
import { CloudRelayTransport, relaySocketUrl } from "../src/debugger/relay";
import { createDebugSession, type DebugSession } from "../src/debugger/session";
import {
  type ConnectionState,
  DebuggerError,
  LocalWsTransport,
  type LocalWsOptions,
  type SocketLike,
} from "../src/debugger/transport";
import contract from "./fixtures/debugger-protocol.json" with { type: "json" };

// Node resolves solid-js to its server build, whose effects never run; the session needs them.
// @ts-expect-error -- the browser build is typed through solid-js itself, not by its path
vi.mock("solid-js", async () => await import("../node_modules/solid-js/dist/solid.js"));
const toasted = vi.hoisted(() => [] as string[]);
vi.mock("../src/ui/Toast", () => ({
  toast: (options: { message: string }) => toasted.push(options.message),
}));

/** Stands in for a browser WebSocket; the test plays the server. */
class FakeSocket implements SocketLike {
  binaryType: BinaryType = "blob";
  readyState = 0;
  readonly sent: unknown[] = [];
  #message: ((event: MessageEvent) => void) | null = null;
  #close: ((reason: string) => void) | null = null;

  addEventListener(
    type: "message" | "close",
    listener: (event: MessageEvent & { reason?: string }) => void,
  ) {
    if (type === "message") {
      this.#message = listener;
    } else {
      this.#close = (reason) => listener({ reason } as MessageEvent & { reason: string });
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

  /** The server closes the socket, saying why when it ends the session on purpose. */
  drop(reason = "") {
    if (this.readyState !== 3) {
      this.readyState = 3;
      this.#close?.(reason);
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

/** Lets answered requests and the effects they start run to the end. */
async function settle() {
  for (let round = 0; round < 20; round += 1) {
    flush();
    await Promise.resolve();
  }
  flush();
}

/** A session over a fake socket; the test plays microscope web. */
function playSession(hello: Record<string, unknown> = {}) {
  const { transport, socket, sockets } = connect({ initialDelayMs: 10 });
  const [status, setStatus] = createSignal<SessionStatus>("idle");
  transport.onState((state) => {
    if (state.kind === "open") {
      setStatus(state.hello.status);
    }
  });
  transport.onEvent((event, body) => {
    const next = statusAfter(event, body);
    if (next !== undefined) {
      setStatus(next);
    }
  });
  const connection: Connection = {
    transport: () => transport,
    state: () => transport.state(),
    status,
    presence: () => null,
  };
  let session: DebugSession | undefined;
  const dispose = createRoot((done) => {
    session = createDebugSession(connection);
    return done;
  });
  const s = session as DebugSession;
  const answered = new Set<number>();
  const play = {
    s,
    socket,
    sockets,
    dispose,
    accept: (more: Record<string, unknown> = {}) =>
      socket().accept({ ...contract.server.hello, ...hello, ...more }),
    event: (event: string, body: unknown = {}) => socket().text({ type: "event", event, body }),
    /** The requests sent for a command, oldest first. */
    sent: (command: string) =>
      socket()
        .requests()
        .filter((each) => each.command === command),
    /** Answers the oldest unanswered request for a command. */
    answer: (command: string, body: unknown) => {
      const request = play.sent(command).find((each) => !answered.has(each.id));
      if (!request) {
        throw new Error(`no ${command} is waiting for an answer`);
      }
      answered.add(request.id);
      socket().text({ type: "response", id: request.id, command, success: true, body });
    },
  };
  return play;
}

const stack = (...ids: number[]) => ({
  stackFrames: ids.map((id) => ({ id, name: `f${id}`, line: 1, column: 1 })),
});

describe("CloudRelayTransport", () => {
  function relay() {
    const sockets: FakeSocket[] = [];
    const states: ConnectionState[] = [];
    const transport = new CloudRelayTransport({
      url: "ws://cloud/api/debug/sessions/7/ws",
      connect: () => {
        const socket = new FakeSocket();
        sockets.push(socket);
        return socket;
      },
    });
    transport.onState((state) => states.push(state));
    return { transport, sockets, states, socket: () => sockets.at(-1) as FakeSocket };
  }

  test("the socket is the page's own server, on the session's path", () => {
    const at = (href: string) => new URL(href) as unknown as Location;
    expect(relaySocketUrl(at("https://microscope.dev/app/debug/s/7"), "7")).toBe(
      "wss://microscope.dev/api/debug/sessions/7/ws",
    );
    expect(relaySocketUrl(at("http://127.0.0.1:9/x"), "a/b")).toBe(
      "ws://127.0.0.1:9/api/debug/sessions/a%2Fb/ws",
    );
  });

  test("a session services ends stays ended, and says why", async () => {
    const { transport, sockets, states, socket } = relay();
    socket().accept();
    const pending = transport.request("threads");
    socket().drop("no one sent a request for 600 seconds, so microscope detached");
    await expect(pending).rejects.toThrow(DebuggerError);
    expect(states.at(-1)).toEqual({
      kind: "closed",
      reason:
        "The remote session ended: no one sent a request for 600 seconds, so microscope detached.",
    });
    vi.advanceTimersByTime(60_000);
    expect(sockets).toHaveLength(1);
  });

  test("a dropped network reconnects, as the local transport does", () => {
    const { sockets, states, socket } = relay();
    socket().accept();
    socket().drop();
    expect(states.at(-1)?.kind).toBe("reconnecting");
    vi.advanceTimersByTime(10_000);
    expect(sockets).toHaveLength(2);
  });

  test("keeps the best recent round trip", async () => {
    const { transport, socket } = relay();
    const heard: number[] = [];
    transport.onRtt((ms) => heard.push(ms));
    expect(transport.rtt()).toBeNull();
    socket().accept();
    for (const wait of [80, 30, 50]) {
      const reply = transport.request("threads");
      vi.advanceTimersByTime(wait);
      const { id } = socket().requests().at(-1) as { id: number };
      socket().text({ type: "response", id, command: "threads", success: true, body: {} });
      await reply;
    }
    // The hello counts as one; each answer adds one, and the best of them is shown.
    expect(heard).toHaveLength(4);
    expect(transport.rtt()).toBe(Math.min(...heard));
    expect(heard.every((ms) => ms >= 0)).toBe(true);
    transport.close();
  });
});

describe("the debug session", () => {
  test("a stop shows no frame until its own stack is read, and an older stack is dropped", async () => {
    const play = playSession();
    const { s } = play;
    // What panes see: every epoch with the frame they would read at it.
    const seen: [number, number | null][] = [];
    createRoot(() =>
      createEffect(
        () => [s.epoch(), s.frame()?.id ?? null] as const,
        ([epoch, frame]) => {
          seen.push([epoch, frame]);
        },
      ),
    );
    play.accept();
    await settle();
    play.answer("threads", { threads: [{ id: 1, name: "main" }] });
    play.answer("stackTrace", stack(10));
    await settle();
    expect(s.frame()?.id).toBe(10);

    // A stop can follow a stop with no continued between, as when another thread stops.
    play.event("stopped", { reason: "step", threadId: 1 });
    await settle();
    const stopped = s.epoch();
    // The frames of the stop before are gone with it, so no pane reads them at this epoch.
    expect(seen.filter(([epoch]) => epoch === stopped).map(([, frame]) => frame)).toEqual([null]);

    // Picking another thread before the stack comes makes that stack stale.
    s.selectThread(2);
    play.answer("stackTrace", stack(20));
    await settle();
    expect(s.frame()).toBeNull();
    play.answer("stackTrace", stack(30));
    await settle();
    expect(s.frame()?.id).toBe(30);
    play.dispose();
  });

  test("a program that exits leaves no threads or frames behind", async () => {
    for (const event of ["exited", "terminated"]) {
      const play = playSession();
      play.accept();
      await settle();
      play.answer("threads", { threads: [{ id: 1, name: "main" }] });
      play.answer("stackTrace", stack(10));
      await settle();
      expect(play.s.frame()?.id).toBe(10);
      const before = play.s.epoch();

      play.event(event, { exitCode: 0 });
      await settle();
      expect(play.s.frame()).toBeNull();
      expect(play.s.threads()).toEqual([]);
      expect(play.s.threadId()).toBeNull();
      expect(play.s.epoch()).toBeGreaterThan(before);
      play.dispose();
    }
  });

  test("a status the hub sends and capabilities that come late both count", async () => {
    expect(statusAfter("microscope/status", { status: "loaded" })).toBe("loaded");
    expect(statusAfter("microscope/status", { status: "nonsense" })).toBeUndefined();
    expect(statusAfter("process", { coreDump: true })).toBeUndefined();
    expect(statusAfter("process", {})).toBe("running");

    const play = playSession({ status: "idle", stop: null, capabilities: null });
    play.accept();
    await settle();
    expect(play.s.filters()).toEqual([]);
    play.event("capabilities", {
      capabilities: { exceptionBreakpointFilters: [{ filter: "fatal", label: "Fatal" }] },
    });
    await settle();
    expect(play.s.filters().map((each) => each.filter)).toEqual(["fatal"]);
    play.dispose();
  });

  test("Stop lets the debugger decide whether the program ends", async () => {
    const play = playSession();
    play.accept();
    await settle();
    expect(play.s.run.stop()).toBe(true);
    // Without terminateDebuggee, it ends a program it launched and leaves one it attached to.
    expect(play.sent("disconnect").map((each) => each.arguments)).toEqual([{}]);
    play.dispose();
  });

  test("run controls do only what the page and the program allow", async () => {
    const viewer = playSession({ role: "view", links: null });
    viewer.accept();
    await settle();
    for (const allowed of Object.values(viewer.s.can)) {
      expect(allowed()).toBe(false);
    }
    expect(viewer.s.run.continue()).toBe(false);
    expect(viewer.s.run.stop()).toBe(false);
    expect(
      viewer
        .socket()
        .requests()
        .map((each) => each.command),
    ).not.toContain("continue");
    viewer.dispose();

    const core = playSession({ process: { coreDump: true } });
    core.accept();
    await settle();
    core.answer("threads", { threads: [{ id: 1, name: "main" }] });
    core.answer("stackTrace", stack(10));
    await settle();
    expect(core.s.run.step("next")).toBe(false);
    expect(core.s.run.continue()).toBe(false);
    expect(core.s.can.stop()).toBe(true);
    core.dispose();

    const running = playSession({ status: "running", stop: null });
    running.accept();
    await settle();
    expect(running.s.run.continue()).toBe(false);
    expect(running.s.run.step("next")).toBe(false);
    expect(running.s.run.pause()).toBe(true);
    expect(running.sent("pause")).toHaveLength(1);
    running.dispose();
  });

  test("breakpoint answers bind to what was sent, and only the latest answer counts", async () => {
    const play = playSession({ status: "idle", stop: null });
    const { s } = play;
    play.accept();
    await settle();
    // Three clicks, each its own task.
    for (const address of ["0x10", "0x20", "0x10"]) {
      s.toggleInstruction(address);
      flush();
    }
    await settle();
    expect(play.sent("setInstructionBreakpoints")).toHaveLength(3);
    // Every list the page publishes, so other pages never see 0x20 with 0x10's id.
    const published = () =>
      play
        .sent("microscope/breakpoints")
        .flatMap(
          (each) =>
            (each.arguments as { instructions: { address: string; id: number }[] }).instructions,
        );
    play.answer("setInstructionBreakpoints", { breakpoints: [{ id: 1, verified: true }] });
    await settle();
    play.answer("setInstructionBreakpoints", {
      breakpoints: [
        { id: 1, verified: true },
        { id: 2, verified: true },
      ],
    });
    await settle();
    for (const each of [...s.instructions(), ...published()]) {
      expect(each.id === null || (each.address === "0x20" && each.id === 2)).toBe(true);
    }
    play.answer("setInstructionBreakpoints", { breakpoints: [{ id: 2, verified: true }] });
    await settle();
    expect(s.instructions()).toMatchObject([{ address: "0x20", id: 2, verified: true }]);
    expect(published().at(-1)).toMatchObject({ address: "0x20", id: 2 });

    // A breakpoint event reaches every kind, not only line breakpoints.
    play.event("breakpoint", { reason: "changed", breakpoint: { id: 2, verified: false } });
    await settle();
    expect(s.instructions()).toMatchObject([{ address: "0x20", id: 2, verified: false }]);
    play.dispose();

    const viewer = playSession({ role: "view", links: null });
    viewer.accept();
    await settle();
    viewer.s.addFunction("main");
    viewer.s.toggleInstruction("0x10");
    await settle();
    expect(viewer.s.functions()).toEqual([]);
    expect(viewer.s.instructions()).toEqual([]);
    expect(viewer.sent("setFunctionBreakpoints")).toEqual([]);
    viewer.dispose();
  });

  test("a failed watchpoint change says why, and a request can be cancelled", async () => {
    const play = playSession();
    play.accept();
    await settle();
    play.answer("threads", { threads: [{ id: 1, name: "main" }] });
    play.answer("stackTrace", stack(10));
    await settle();
    const watched = play.s.watch("x");
    play.answer("dataBreakpointInfo", { dataId: "x@1", description: "x" });
    await settle();
    play.answer("setDataBreakpoints", { breakpoints: [{ id: 3, verified: true }] });
    await settle();
    play.answer("microscope/breakpoints", {});
    await watched;
    await settle();
    expect(play.s.watchpoints()).toMatchObject([{ dataId: "x@1", id: 3 }]);

    toasted.length = 0;
    play.s.unwatch("x@1");
    const [, removing] = play.sent("setDataBreakpoints");
    play.socket().text({
      type: "response",
      id: removing?.id,
      command: "setDataBreakpoints",
      success: false,
      error: "failed",
      message: "the watchpoint could not be removed",
    });
    await settle();
    expect(toasted).toEqual(["the watchpoint could not be removed"]);

    const abort = new AbortController();
    const asked = play.s.request("threads", {}, { signal: abort.signal }).catch((error) => error);
    abort.abort();
    expect(await asked).toMatchObject({ code: "cancelled" });
    expect(play.socket().requests().at(-1)).toMatchObject({ type: "cancel" });
    play.dispose();
  });

  test("reconnecting to the same stop counts it once", async () => {
    const play = playSession({
      stop: { reason: "breakpoint", threadId: 1, hitBreakpointIds: [5] },
    });
    play.accept();
    await settle();
    expect(play.s.hits().get(5)).toBe(1);
    expect(play.s.stops()).toHaveLength(1);

    play.socket().drop();
    vi.advanceTimersByTime(10);
    play.accept();
    await settle();
    expect(play.s.hits().get(5)).toBe(1);
    expect(play.s.stops()).toHaveLength(1);
    // Its stack is read again: frame ids from before the drop may be gone.
    expect(play.sent("stackTrace")).toHaveLength(1);

    // Back to a program that runs now: what it showed stopped is gone.
    play.answer("threads", { threads: [{ id: 1, name: "main" }] });
    play.answer("stackTrace", stack(10));
    await settle();
    play.socket().drop();
    vi.advanceTimersByTime(20);
    play.accept({ status: "running", stop: null });
    await settle();
    expect(play.s.frame()).toBeNull();
    play.dispose();
  });
});
