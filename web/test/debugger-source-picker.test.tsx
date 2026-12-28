import { createRoot, createSignal, flush } from "solid-js";
import { expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import type { Connection } from "../src/debugger/connection";
import { type Focus, SourcePane } from "../src/debugger/panes/Source";
import type { SessionStatus } from "../src/debugger/protocol";
import { createDebugSession } from "../src/debugger/session";
import type { ConnectionState, DebuggerTransport, Reply } from "../src/debugger/transport";
import { expectAccessible, render } from "./render";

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

    const picker = page.getByRole("combobox", { name: "Source file" });
    const options = () =>
      [...picker.element().querySelectorAll("option")].map((option) => option.textContent);

    await expect.poll(options).toEqual(["Pick a source file", "server.cjs"]);
    const toggle = page.getByRole("checkbox", { name: /Runtime \(2\)/u });
    await expect.element(toggle).toBeVisible();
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
    await expect.poll(options).toEqual(["Pick a source file", "routes/orders.cjs", "server.cjs"]);

    // Toggling Runtime reveals deemphasized sources with disambiguated folder paths.
    await userEvent.click(toggle);
    await expect
      .poll(options)
      .toEqual([
        "Pick a source file",
        "routes/orders.cjs",
        "server.cjs",
        "uv/src/mod.rs",
        "v8/src/mod.rs",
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
    const picker = page.getByRole("combobox", { name: "Source file" });
    await expect.element(picker).toHaveValue("/app/src/main.rs");

    sources = [{ path: "/app/src/frame.rs" }, { path: "/app/src/main.rs" }];
    await session.refreshLoadedSources();
    flush();
    // Not polled: something else sets the picker again later.
    const { options, value } = picker.element() as HTMLSelectElement;
    expect([options.length, value]).toEqual([2, "/app/src/main.rs"]);
  } finally {
    dispose();
  }
});
