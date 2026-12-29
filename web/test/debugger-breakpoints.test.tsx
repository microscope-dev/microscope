import { createRoot, createSignal, flush } from "solid-js";
import { expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import type { Connection } from "../src/debugger/connection";
import { BreakpointsPane } from "../src/debugger/panes/Breakpoints";
import { SignalsPane } from "../src/debugger/panes/Program";
import { type Focus } from "../src/debugger/panes/Source";
import type { SessionStatus } from "../src/debugger/protocol";
import { createDebugSession } from "../src/debugger/session";
import type { ConnectionState, DebuggerTransport, Reply } from "../src/debugger/transport";
import { expectAccessible, render } from "./render";
import { SourceHarness as SourcePane } from "./sourceHarness";

function fakeConnection(
  handler: (command: string, args?: unknown) => Reply["body"],
  initialStatus: SessionStatus = "loaded",
) {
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
      stop: null,
      process: null,
      breakpoints: null,
      links: null,
    },
  };
  const [status] = createSignal<SessionStatus>(initialStatus);
  const transport: DebuggerTransport = {
    request: (command, args) => {
      sent.push({ command, args });
      return Promise.resolve({ body: handler(command, args), bytes: null });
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
    for (const listener of eventListeners) {
      listener(event, body);
    }
  };
  return { connection, emit, sent };
}

test("a filter refresh preserves a draft signal condition until the saved condition changes", async () => {
  const { connection, emit } = fakeConnection(() => ({}));
  render(() => <SignalsPane session={createDebugSession(connection)} />);
  emit("capabilities", {
    capabilities: {
      exceptionBreakpointFilters: [
        { filter: "routine", label: "Routine signals", default: true, supportsCondition: true },
      ],
    },
  });
  flush();
  const field = page.getByRole("textbox", { name: "Only these, for Routine signals" });
  await field.fill("SIGINT");
  const refresh = (condition: string) => {
    emit("microscope/breakpoints", {
      client: 2,
      breakpoints: { exceptions: [{ filter: "routine", enabled: true, condition }] },
    });
    flush();
  };
  refresh("");
  await expect.element(field).toHaveValue("SIGINT");
  refresh("SIGTERM");
  await expect.element(field).toHaveValue("SIGTERM");
});

test("console breakpoints reconcile new/changed/removed without colliding with setBreakpoints", async () => {
  const { connection, emit, sent } = fakeConnection((command, args) => {
    if (command === "setBreakpoints") {
      const bps = (args as { breakpoints: { line: number }[] }).breakpoints;
      return {
        breakpoints: bps.map((each, i) => ({ id: 100 + i, line: each.line, verified: true })),
      };
    }
    if (command === "setFunctionBreakpoints") {
      const bps = (args as { breakpoints: { name: string }[] }).breakpoints;
      return {
        breakpoints: bps.map((_, i) => ({ id: 200 + i, verified: true })),
      };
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

    // Console adds a pending line breakpoint (Group::Console) and a function breakpoint.
    emit("breakpoint", {
      reason: "new",
      breakpoint: {
        id: 7,
        verified: false,
        reason: "pending",
        message: "waiting for script",
        source: { name: "server.cjs", path: "/app/server.cjs" },
        line: 41,
      },
    });
    emit("breakpoint", {
      reason: "new",
      breakpoint: {
        id: 8,
        verified: true,
        message: "js:handleOrder",
      },
    });

    await expect.poll(() => session.consoleBreakpoints().length).toBe(2);
    expect(session.consoleBreakpoints()[0]).toMatchObject({
      id: 7,
      verified: false,
      line: 41,
      source: { name: "server.cjs", path: "/app/server.cjs" },
    });

    // Adding a web line breakpoint in the SAME file must NOT include the console breakpoint in setBreakpoints.
    session.toggleLine({ name: "server.cjs", path: "/app/server.cjs" }, 12);
    await expect
      .poll(() => sent.filter((each) => each.command === "setBreakpoints").length)
      .toBe(1);
    const setLinesCall = sent.find((each) => each.command === "setBreakpoints");
    expect(setLinesCall?.args).toMatchObject({
      source: { name: "server.cjs", path: "/app/server.cjs" },
      breakpoints: [{ line: 12 }],
    });
    expect(session.consoleBreakpoints().map((each) => each.id)).toEqual([7, 8]);

    // Adding a web function breakpoint must NOT include the console breakpoint in setFunctionBreakpoints.
    session.addFunction("main");
    await expect
      .poll(() => sent.filter((each) => each.command === "setFunctionBreakpoints").length)
      .toBe(1);
    const setFnsCall = sent.find((each) => each.command === "setFunctionBreakpoints");
    expect(setFnsCall?.args).toEqual({ breakpoints: [{ name: "main" }] });

    // Console breakpoint resolves later via `changed`.
    emit("breakpoint", {
      reason: "changed",
      breakpoint: {
        id: 7,
        verified: true,
        source: { name: "server.cjs", path: "/app/server.cjs" },
        line: 41,
      },
    });
    await expect.poll(() => session.consoleBreakpoints()[0]?.verified).toBe(true);

    // Deleting a web-owned breakpoint from the console (`removed`) drops it without resending setBreakpoints.
    const setCallsBefore = sent.filter((each) => each.command === "setBreakpoints").length;
    emit("breakpoint", {
      reason: "removed",
      breakpoint: { id: 100, verified: false },
    });
    await expect.poll(() => session.lines().get("/app/server.cjs") ?? []).toEqual([]);
    expect(sent.filter((each) => each.command === "setBreakpoints").length).toBe(setCallsBefore);

    // Removing a console breakpoint via `removed` drops it cleanly.
    emit("breakpoint", {
      reason: "removed",
      breakpoint: { id: 8, verified: false },
    });
    await expect.poll(() => session.consoleBreakpoints().map((each) => each.id)).toEqual([7]);
  } finally {
    dispose();
  }
});

test("BreakpointsPane and SourcePane display and delete console breakpoints", async () => {
  const fetchSpy = vi
    .spyOn(globalThis, "fetch")
    .mockImplementation(() => Promise.resolve(new Response("line1\nline2\nline3\nline4\n")));

  const { connection, emit, sent } = fakeConnection((command) => {
    if (command === "loadedSources") {
      return {
        sources: [
          {
            name: "server.cjs",
            path: "/app/server.cjs",
            origin: "script",
            presentationHint: "normal",
          },
        ],
      };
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
    const [focus, setFocus] = createSignal<Focus>({ src: "/app/server.cjs", line: 0 });

    render(() => (
      <div>
        <BreakpointsPane session={session} setFocus={setFocus} />
        <SourcePane session={session} focus={focus} setFocus={setFocus} />
      </div>
    ));

    emit("breakpoint", {
      reason: "new",
      breakpoint: {
        id: 11,
        verified: false,
        reason: "pending",
        message: "waiting for script",
        source: { name: "server.cjs", path: "/app/server.cjs" },
        line: 3,
      },
    });

    const list = page.getByRole("list", { name: "Breakpoints" });
    await expect.element(list).toMatchTextContent(/console/u);
    await expect.element(list).toMatchTextContent(/server\.cjs:3/u);
    await expect.element(list).toMatchTextContent(/waiting for script/u);
    await expect.poll(() => document.querySelectorAll(".ms-bp-pending").length).toBe(1);
    await expectAccessible();

    // Once verified, the gutter dot switches from pending to bound.
    emit("breakpoint", {
      reason: "changed",
      breakpoint: {
        id: 11,
        verified: true,
        source: { name: "server.cjs", path: "/app/server.cjs" },
        line: 3,
      },
    });
    await expect.poll(() => document.querySelectorAll(".ms-bp-bound").length).toBe(1);

    // Clicking the location link focuses that file and line.
    await userEvent.click(list.getByRole("button", { name: "server.cjs:3" }));
    expect(focus()).toEqual({ src: "/app/server.cjs", line: 3 });

    // Deleting from BreakpointsPane sends microscope/removeBreakpoint with the DAP id.
    await userEvent.click(list.getByRole("button", { name: "Delete server.cjs:3" }));
    await expect
      .poll(() => sent.some((each) => each.command === "microscope/removeBreakpoint"))
      .toBe(true);
    expect(sent.find((each) => each.command === "microscope/removeBreakpoint")?.args).toEqual({
      id: 11,
    });
    await expect.poll(() => session.consoleBreakpoints().length).toBe(0);
    await expect.poll(() => document.querySelectorAll(".ms-bp-bound").length).toBe(0);
  } finally {
    dispose();
    fetchSpy.mockRestore();
  }
});
