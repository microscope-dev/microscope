import { createRoot, createSignal, flush } from "solid-js";
import { expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import type { Connection } from "../src/debugger/connection";
import { CallStack, Tasks, Threads } from "../src/debugger/panes/Execution";
import { VariablesPane, WatchPane } from "../src/debugger/panes/Values";
import type { SessionStatus } from "../src/debugger/protocol";
import { createDebugSession, type DebugSession, type Frame } from "../src/debugger/session";
import type { ConnectionState, DebuggerTransport, Reply } from "../src/debugger/transport";
import { expectAccessible, render } from "./render";

function fakeConnection(
  handler: (command: string, args?: unknown) => Reply["body"],
  initialStatus: SessionStatus = "running",
) {
  const eventListeners = new Set<(event: string, body: unknown) => void>();
  const stateListeners = new Set<(state: ConnectionState) => void>();
  const openState: ConnectionState = {
    kind: "open",
    hello: {
      client: 1,
      role: "control",
      version: "0.1.0",
      capabilities: null,
      status: initialStatus,
      stop: null,
      process: null,
      breakpoints: null,
      links: null,
    },
  };
  const [status, setStatus] = createSignal<SessionStatus>(initialStatus);
  const transport: DebuggerTransport = {
    request: (command, args) => Promise.resolve({ body: handler(command, args), bytes: null }),
    onEvent: (listener) => {
      eventListeners.add(listener);
      return () => eventListeners.delete(listener);
    },
    onState: (listener) => {
      stateListeners.add(listener);
      return () => stateListeners.delete(listener);
    },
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
  const emit = (event: string, body: unknown) => {
    if (event === "stopped") {
      setStatus("stopped");
    }
    for (const listener of eventListeners) {
      listener(event, body);
    }
  };
  return { connection, emit };
}

test("session selects the first non-subtle frame on stop and thread selection", async () => {
  const stacks = new Map<number, unknown[]>([
    [
      1,
      [
        { id: 10, name: "__libc_poll", line: 0, column: 0, presentationHint: "subtle" },
        { id: 11, name: "v8::DebugBreak", line: 0, column: 0, presentationHint: "subtle" },
        {
          id: 12,
          name: "handleOrder",
          line: 41,
          column: 1,
          source: { name: "server.cjs", path: "/app/server.cjs" },
        },
      ],
    ],
    [
      2,
      [
        { id: 20, name: "futex_wait", line: 0, column: 0, presentationHint: "subtle" },
        {
          id: 21,
          name: "workerLoop",
          line: 12,
          column: 1,
          source: { name: "worker.cjs", path: "/app/worker.cjs" },
        },
      ],
    ],
    [
      3,
      [
        { id: 30, name: "epoll_wait", line: 0, column: 0, presentationHint: "subtle" },
        { id: 31, name: "uv__io_poll", line: 0, column: 0, presentationHint: "subtle" },
      ],
    ],
  ]);

  const { connection, emit } = fakeConnection((command, args) => {
    if (command === "threads") {
      return {
        threads: [
          { id: 1, name: "main" },
          { id: 2, name: "worker" },
          { id: 3, name: "io" },
        ],
      };
    }
    if (command === "stackTrace") {
      const threadId = (args as { threadId: number }).threadId;
      return { stackFrames: stacks.get(threadId) ?? [] };
    }
    return {};
  });

  let dispose = () => {};
  const session = createRoot((d) => {
    dispose = d;
    return createDebugSession(connection);
  });
  try {
    flush();

    emit("stopped", { reason: "breakpoint", threadId: 1 });
    await expect.poll(() => session.frame()?.name).toBe("handleOrder");
    expect(session.frameIndex()).toBe(2);
    expect(session.stops()[0]?.where).toBe("handleOrder at server.cjs:41");

    // Selecting another thread skips its leading subtle frames too.
    session.selectThread(2);
    await expect.poll(() => session.frame()?.name).toBe("workerLoop");
    expect(session.frameIndex()).toBe(1);

    // All-subtle stack falls back to index 0.
    session.selectThread(3);
    await expect.poll(() => session.frame()?.name).toBe("epoll_wait");
    expect(session.frameIndex()).toBe(0);

    // Explicit frame index override on selectThread is respected.
    session.selectThread(1, 0);
    await expect.poll(() => session.frame()?.name).toBe("__libc_poll");
    expect(session.frameIndex()).toBe(0);
  } finally {
    dispose();
  }
});

function mockSession(initialFrames: Frame[], initialIndex: number) {
  const [frames, setFrames] = createSignal(initialFrames);
  const [frameIndex, setFrameIndex] = createSignal(initialIndex);
  const [epoch, setEpoch] = createSignal(1);
  const [threadId, setThreadId] = createSignal<number | null>(1);
  const session = {
    shownStatus: () => "stopped" as const,
    shownFrame: () => frames()[frameIndex()] ?? null,
    frames,
    frameIndex,
    selectFrame: (index: number) => setFrameIndex(index),
    epoch,
    threadId,
  } as unknown as DebugSession;
  return { session, setFrames, setFrameIndex, setEpoch, setThreadId };
}

test("CallStack folds leading subtle runtime frames and expands on demand", async () => {
  const frames: Frame[] = [
    { id: 1, name: "__libc_read", line: 0, column: 0, source: null, pc: null, subtle: true },
    { id: 2, name: "v8::DebugBreak", line: 0, column: 0, source: null, pc: null, subtle: true },
    {
      id: 3,
      name: "handleOrder",
      line: 41,
      column: 1,
      source: { name: "server.cjs", path: "/app/server.cjs" },
      pc: null,
      subtle: false,
    },
    {
      id: 4,
      name: "onRequest",
      line: 18,
      column: 1,
      source: { name: "server.cjs", path: "/app/server.cjs" },
      pc: null,
      subtle: false,
    },
  ];
  const { session } = mockSession(frames, 2);

  render(() => <CallStack session={session} />);

  const toggle = page.getByRole("button", { name: /2 runtime frames hidden/u });
  await expect.element(toggle).toBeVisible();
  await expect.element(toggle).toHaveAttribute("aria-expanded", "false");
  await expect.element(page.getByRole("button", { name: /__libc_read/u })).not.toBeInTheDocument();

  const jsFrame = page.getByRole("button", { name: /#2.*handleOrder at server\.cjs:41/u });
  await expect.element(jsFrame).toBeVisible();
  await expect.element(jsFrame).toHaveAttribute("aria-current", "true");
  await expectAccessible();

  // Expand to inspect hidden runtime frames and select #0.
  await userEvent.click(toggle);
  const hideToggle = page.getByRole("button", { name: /Hide 2 runtime frames/u });
  await expect.element(hideToggle).toHaveAttribute("aria-expanded", "true");
  const libcFrame = page.getByRole("button", { name: /#0.*__libc_read/u });
  await expect.element(libcFrame).toBeVisible();
  await userEvent.click(libcFrame);
  expect(session.frameIndex()).toBe(0);
  await expect.element(libcFrame).toHaveAttribute("aria-current", "true");

  // Clicking a non-subtle frame while expanded keeps true frame indices.
  const caller = page.getByRole("button", { name: /#3.*onRequest at server\.cjs:18/u });
  await userEvent.click(caller);
  expect(session.frameIndex()).toBe(3);

  // Collapsing hides runtime frames again.
  await userEvent.click(hideToggle);
  await expect.element(page.getByRole("button", { name: /__libc_read/u })).not.toBeInTheDocument();
  await expect.element(caller).toHaveAttribute("aria-current", "true");

  // Explicitly selecting a leading subtle frame expands the runtime frames automatically.
  session.selectFrame(0);
  await expect.element(page.getByRole("button", { name: /#0.*__libc_read/u })).toBeVisible();
  await expect
    .element(page.getByRole("button", { name: /#0.*__libc_read/u }))
    .toHaveAttribute("aria-current", "true");
});

test("threads and tasks show their debugger labels once and select by their session IDs", async () => {
  const [threadId, selectThread] = createSignal(17);
  const thread = "Thread 17 — at breakpoint 2";
  const task = "[6] main.serve — IO wait";
  const session = {
    shownStatus: () => "stopped",
    threads: () => [
      { id: 17, kind: "thread", name: thread },
      { id: 101, kind: "task", name: task },
    ],
    threadId,
    selectThread,
  } as unknown as DebugSession;
  render(() => (
    <>
      <Threads session={session} />
      <Tasks session={session} />
    </>
  ));
  const current = page.getByRole("button", { name: thread, exact: true });
  const waiting = page.getByRole("button", { name: task, exact: true });
  await expect.element(current).toHaveAttribute("aria-current", "true");
  await userEvent.click(waiting);
  expect(threadId()).toBe(101);
  await expect.element(waiting).toHaveAttribute("aria-current", "true");
});

test("VariablesPane and WatchPane never query or display stale frame references on step", async () => {
  let stopNumber = 0;
  const scopeRequests: number[] = [];
  const evalRequests: number[] = [];
  let releaseSecondStack: () => void = () => {};

  const eventListeners = new Set<(event: string, body: unknown) => void>();
  const [status, setStatus] = createSignal<SessionStatus>("running");
  const openState: ConnectionState = {
    kind: "open",
    hello: {
      client: 1,
      role: "control",
      version: "0.1.0",
      capabilities: null,
      status: "running",
      stop: null,
      process: null,
      breakpoints: null,
      links: null,
    },
  };
  const transport: DebuggerTransport = {
    request: (command, args) => {
      if (command === "threads") {
        return Promise.resolve({ body: { threads: [{ id: 1, name: "main" }] }, bytes: null });
      }
      if (command === "stackTrace") {
        if (stopNumber === 1) {
          return Promise.resolve({
            body: {
              stackFrames: [
                {
                  id: 88,
                  name: "outer",
                  line: 9,
                  column: 1,
                  source: { name: "a.cjs", path: "/a.cjs" },
                },
              ],
            },
            bytes: null,
          });
        }
        return new Promise<Reply>((resolve) => {
          releaseSecondStack = () =>
            resolve({
              body: {
                stackFrames: [
                  {
                    id: 92,
                    name: "outer",
                    line: 10,
                    column: 1,
                    source: { name: "a.cjs", path: "/a.cjs" },
                  },
                ],
              },
              bytes: null,
            });
        });
      }
      if (command === "scopes") {
        const frameId = (args as { frameId: number }).frameId;
        scopeRequests.push(frameId);
        if (stopNumber === 2 && frameId === 88) {
          return Promise.reject(new Error("frame reference 88 is stale"));
        }
        return Promise.resolve({
          body: {
            scopes: [{ name: "Locals", variablesReference: frameId * 10, expensive: false }],
          },
          bytes: null,
        });
      }
      if (command === "variables") {
        const ref = (args as { variablesReference: number }).variablesReference;
        return Promise.resolve({
          body: {
            variables: [
              { name: "r", value: ref === 880 ? "1" : "2", type: "number", variablesReference: 0 },
            ],
          },
          bytes: null,
        });
      }
      if (command === "evaluate") {
        const frameId = (args as { frameId: number }).frameId;
        evalRequests.push(frameId);
        if (stopNumber === 2 && frameId === 88) {
          return Promise.reject(new Error("frame reference 88 is stale"));
        }
        return Promise.resolve({
          body: { result: frameId === 88 ? "1" : "2", type: "number", variablesReference: 0 },
          bytes: null,
        });
      }
      if (command === "next") {
        return Promise.resolve({ body: {}, bytes: null });
      }
      return Promise.resolve({ body: {}, bytes: null });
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
  const emit = (event: string, body: unknown) => {
    if (event === "stopped") {
      setStatus("stopped");
    } else if (event === "continued") {
      setStatus("running");
    }
    for (const listener of eventListeners) {
      listener(event, body);
    }
  };

  let dispose = () => {};
  const session = createRoot((d) => {
    dispose = d;
    return createDebugSession(connection);
  });
  session.addWatch("r");

  render(() => (
    <>
      <VariablesPane session={session} showMemory={() => {}} />
      <WatchPane session={session} showMemory={() => {}} />
    </>
  ));

  // Stop 1 loads frame 88 and displays r = 1.
  stopNumber = 1;
  emit("stopped", { reason: "breakpoint", threadId: 1 });
  await expect.poll(() => scopeRequests.includes(88)).toBe(true);
  await expect.poll(() => evalRequests.includes(88)).toBe(true);

  // Step over: run.step clears the active frame reference immediately before continued/stopped.
  expect(session.run.step("next")).toBe(true);
  flush();
  expect(session.frame()).toBeNull();

  // Stop 2 arrives (without waiting for stackTrace yet): panes must NOT re-query stale frame 88.
  stopNumber = 2;
  emit("stopped", { reason: "step", threadId: 1 });
  flush();
  await Promise.resolve();
  expect(scopeRequests.filter((id) => id === 88)).toHaveLength(1);
  expect(evalRequests.filter((id) => id === 88)).toHaveLength(1);

  // Once Stop 2's stack arrives with frame 92, panes query frame 92 cleanly with no stale error.
  releaseSecondStack();
  await expect.poll(() => scopeRequests.includes(92)).toBe(true);
  await expect.poll(() => evalRequests.includes(92)).toBe(true);
  await expect.element(page.getByText(/is stale/u)).not.toBeInTheDocument();

  dispose();
});
