import { createRoot, createSignal, flush } from "solid-js";
import { expect, test, vi } from "vitest";

import type { Connection } from "../src/debugger/connection";
import { type Focus, inlineValues } from "../src/debugger/panes/Source";
import type { SessionStatus } from "../src/debugger/protocol";
import { createDebugSession } from "../src/debugger/session";
import type { ConnectionState, DebuggerTransport, Reply } from "../src/debugger/transport";
import { render } from "./render";
import { SourceHarness as SourcePane } from "./sourceHarness";

const INLINE_PY = [
  "def discount(price):",
  "    price = price * 0.9",
  "    return price",
  "",
  "",
  "def total(price):",
  "    tax = price * 0.2",
  "    return price + tax",
  "",
  "",
  "def refund(price):",
  "    price = -price",
  "    return price",
];

test("inlineValues bounds hints to lines within the running function starting at startLine", () => {
  const locals = new Map([
    ["price", "50"],
    ["tax", "10.0"],
  ]);
  const hints = inlineValues(INLINE_PY, 8, locals, 6);

  expect(hints.has(1)).toBe(false);
  expect(hints.has(2)).toBe(false);
  expect(hints.has(3)).toBe(false);
  expect(hints.get(6)).toBe("price = 50");
  expect(hints.get(7)).toBe("tax = 10.0, price = 50");
  expect(hints.get(8)).toBe("price = 50, tax = 10.0");
  expect(hints.has(11)).toBe(false);
});

test("SourcePane bounds inline hints using DAP scope.line and combines arguments and locals", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = vi.fn(() =>
    Promise.resolve(new Response(INLINE_PY.join("\n"), { status: 200 })),
  ) as typeof fetch;

  const eventListeners = new Set<(event: string, body: unknown) => void>();
  const openState: ConnectionState = {
    kind: "open",
    hello: {
      client: 1,
      role: "control",
      version: "0.1.0",
      capabilities: null,
      status: "stopped",
      stop: { threadId: 1, reason: "breakpoint", description: "at breakpoint 1" },
      process: null,
      breakpoints: null,
      links: null,
    },
  };
  const [status] = createSignal<SessionStatus>("stopped");
  const transport: DebuggerTransport = {
    request: (command, args): Promise<Reply> => {
      if (command === "loadedSources") {
        return Promise.resolve({
          body: { sources: [{ name: "inline.py", path: "/app/inline.py" }] },
          bytes: null,
        });
      }
      if (command === "threads") {
        return Promise.resolve({ body: { threads: [{ id: 1, name: "main" }] }, bytes: null });
      }
      if (command === "stackTrace") {
        return Promise.resolve({
          body: {
            stackFrames: [
              {
                id: 10,
                name: "total",
                line: 8,
                column: 1,
                source: { name: "inline.py", path: "/app/inline.py" },
              },
            ],
          },
          bytes: null,
        });
      }
      if (command === "scopes") {
        return Promise.resolve({
          body: {
            scopes: [
              { name: "Arguments", variablesReference: 101, expensive: false, line: 6 },
              { name: "Locals", variablesReference: 102, expensive: false, line: 6 },
            ],
          },
          bytes: null,
        });
      }
      if (command === "variables") {
        const ref = (args as { variablesReference?: number } | undefined)?.variablesReference;
        if (ref === 101) {
          return Promise.resolve({
            body: { variables: [{ name: "price", value: "50" }] },
            bytes: null,
          });
        }
        if (ref === 102) {
          return Promise.resolve({
            body: { variables: [{ name: "tax", value: "10.0" }] },
            bytes: null,
          });
        }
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

  let dispose = () => {};
  const session = createRoot((d) => {
    dispose = d;
    return createDebugSession(connection);
  });
  try {
    flush();
    const [focus, setFocus] = createSignal<Focus>({ src: "/app/inline.py", line: 8 });
    const container = render(() => (
      <SourcePane session={session} focus={focus} setFocus={setFocus} />
    ));
    await vi.waitFor(() => {
      const lines = [...container.querySelectorAll(".cm-line")].map((el) => el.textContent ?? "");
      expect(lines.length).toBe(INLINE_PY.length);
      expect(lines[7]).toContain("price = 50");
      expect(lines[7]).toContain("tax = 10.0");
    });
    const lines = [...container.querySelectorAll(".cm-line")].map((el) => el.textContent ?? "");
    // Lines belonging to discount() (lines 1-3, 0-indexed 0-2) must NOT show total()'s price = 50.
    expect(lines[0]).not.toContain("price = 50");
    expect(lines[1]).not.toContain("price = 50");
    expect(lines[2]).not.toContain("price = 50");
    // Lines belonging to total() (lines 6-8, 0-indexed 5-7) show inline hints.
    expect(lines[5]).toContain("price = 50");
    expect(lines[6]).toContain("tax = 10.0");
  } finally {
    dispose();
    globalThis.fetch = originalFetch;
  }
});
