import { createRoot, createSignal, flush } from "solid-js";
import { expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import type { Connection } from "../src/debugger/connection";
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
    request: (command, args) => Promise.resolve({ body: handler(command, args), bytes: null }),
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
  return { connection, emit };
}

test("a source burst updates once and cannot outlive its program", async () => {
  const { connection, emit } = fakeConnection(() => ({}));
  let dispose = () => {};
  const session = createRoot((d) => {
    dispose = d;
    return createDebugSession(connection);
  });
  const add = (path: string) => emit("loadedSource", { reason: "new", source: { path } });
  const nextFrame = () =>
    new Promise<number>((resolve) => {
      requestAnimationFrame(resolve);
    });
  try {
    flush();
    add("/app/b.rs");
    flush();
    add("/app/a.rs");
    flush();
    expect(session.loadedSources()).toEqual([]);
    await nextFrame();
    flush();
    expect(session.loadedSources().map((source) => source.path)).toEqual([
      "/app/a.rs",
      "/app/b.rs",
    ]);

    add("/app/stale.rs");
    emit("terminated", {});
    await nextFrame();
    flush();
    expect(session.loadedSources()).toEqual([]);
  } finally {
    dispose();
  }
});

test("SourcePane lists program scripts first, updates on loadedSource, and hides runtime sources behind a toggle", async () => {
  const { connection, emit } = fakeConnection((command) => {
    if (command === "loadedSources") {
      return {
        sources: [
          {
            name: "server.cjs",
            path: "/app/server.cjs",
            origin: "script",
            presentationHint: "normal",
          },
          {
            name: "mod.rs",
            path: "/build/node/deps/v8/src/mod.rs",
            origin: "runtime",
            presentationHint: "deemphasize",
          },
          {
            name: "mod.rs",
            path: "/build/node/deps/uv/src/mod.rs",
            origin: "runtime",
            presentationHint: "deemphasize",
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
    const [focus, setFocus] = createSignal<Focus>({ src: "", line: 0 });
    render(() => <SourcePane session={session} focus={focus} setFocus={setFocus} />);

    await userEvent.click(page.getByRole("button", { name: /^Open file/u }));
    const options = () =>
      Array.from(document.querySelectorAll("[role=option]"), (o) => o.getAttribute("title"));
    await expect.poll(options).toEqual(["/app/server.cjs"]);
    const toggle = page.getByRole("checkbox", { name: "Dependencies and runtime" });
    await expect.element(toggle).not.toBeChecked();
    await expectAccessible();

    // Live loadedSource event adds a newly parsed JS script immediately in program order.
    emit("loadedSource", {
      reason: "new",
      source: {
        name: "orders.cjs",
        path: "/app/routes/orders.cjs",
        origin: "script",
        presentationHint: "normal",
      },
    });
    await expect.poll(options).toEqual(["/app/server.cjs", "/app/routes/orders.cjs"]);
    await userEvent.click(toggle);
    await expect
      .poll(options)
      .toEqual([
        "/app/server.cjs",
        "/app/routes/orders.cjs",
        "/build/node/deps/uv/src/mod.rs",
        "/build/node/deps/v8/src/mod.rs",
      ]);
  } finally {
    dispose();
  }
});

test("SourcePane keeps the open file picked when the list of sources arrives", async () => {
  let sources: { path: string }[] = [];
  const { connection } = fakeConnection((command) =>
    command === "loadedSources" ? { sources } : {},
  );
  let dispose = () => {};
  const session = createRoot((d) => {
    dispose = d;
    return createDebugSession(connection);
  });
  try {
    flush();
    const [focus, setFocus] = createSignal<Focus>({ src: "/app/src/main.rs", line: 1 });
    render(() => <SourcePane session={session} focus={focus} setFocus={setFocus} />);
    const path = page.getByTitle("/app/src/main.rs").first();
    await expect.element(path).toBeVisible();
    sources = [{ path: "/app/src/frame.rs" }, { path: "/app/src/main.rs" }];
    await session.refreshLoadedSources();
    flush();
    await expect.element(path).toBeVisible();
  } finally {
    dispose();
  }
});
