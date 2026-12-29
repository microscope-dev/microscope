import { createRoot, createSignal, flush } from "solid-js";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

import type { Connection } from "../src/debugger/connection";
import { CallStack, RunToolbar, Threads } from "../src/debugger/panes/Execution";
import { MemoryPane } from "../src/debugger/panes/Memory";
import { ModulesPane } from "../src/debugger/panes/Program";
import { type Focus } from "../src/debugger/panes/Source";
import { VariablesPane } from "../src/debugger/panes/Values";
import type { SessionStatus } from "../src/debugger/protocol";
import { createDebugSession, HOLD_MS } from "../src/debugger/session";
import type { ConnectionState, DebuggerTransport, Reply } from "../src/debugger/transport";
import { act, render } from "./render";
import { SourceHarness as SourcePane } from "./sourceHarness";

const OPEN: ConnectionState = {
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

/** A program whose nth stop is on line n of `work`, where `n` reads as `values[n - 1]`. */
function program(values: readonly string[]) {
  const [status, setStatus] = createSignal<SessionStatus>("running");
  const listeners = new Set<(event: string, body: unknown) => void>();
  const sent: string[] = [];
  let stop = 0;
  let refuse = "";

  const body = (command: string): unknown => {
    switch (command) {
      case "threads":
        return { threads: [{ id: 1, name: "main" }] };
      case "stackTrace":
        return {
          stackFrames: [
            { id: stop, name: "work", line: stop, column: 1, source: { path: "/work.rs" } },
          ],
        };
      case "scopes":
        return { scopes: [{ name: "Locals", variablesReference: stop * 10, expensive: false }] };
      case "variables":
        return { variables: [{ name: "n", value: values[stop - 1], variablesReference: 0 }] };
      default:
        return {};
    }
  };
  const transport: DebuggerTransport = {
    request: (command): Promise<Reply> => {
      sent.push(command);
      return command === refuse
        ? Promise.reject(new Error("refused"))
        : Promise.resolve({
            body: body(command),
            bytes: command === "readMemory" ? new Uint8Array(4096).fill(0xa0 + stop) : null,
          });
    },
    onEvent: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    onState: () => () => {},
    state: () => OPEN,
    presence: () => null,
    close: () => {},
  };
  const connection: Connection = {
    transport: () => transport,
    state: () => OPEN,
    status,
    presence: () => null,
  };
  const emit = (event: string, next: SessionStatus, about: object = {}) =>
    act(() => {
      setStatus(next);
      for (const listener of listeners) {
        listener(event, { reason: "step", threadId: 1, ...about });
      }
    });

  let dispose = () => {};
  const session = createRoot((d) => {
    dispose = d;
    return createDebugSession(connection);
  });
  flush();
  return {
    session,
    sent,
    dispose,
    refuse: (command: string) => {
      refuse = command;
    },
    starts: (startMethod = "launch") => emit("process", "running", { startMethod }),
    runs: () => emit("continued", "running"),
    ends: (exitCode = 0) => emit("exited", "ended", { exitCode }),
    /** An event that leaves the status as it is. */
    says: async (event: string, about?: object) => {
      emit(event, status(), about);
      await settle();
    },
    stops: async () => {
      stop += 1;
      emit("stopped", "stopped");
      await settle();
    },
  };
}

/** Lets every answer on its way arrive, without moving the clock. */
const settle = () => vi.advanceTimersByTimeAsync(0);

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
});
afterEach(() => {
  vi.useRealTimers();
});

test("a quick step keeps the stop on screen but gives nothing to ask about", async () => {
  const p = program(["1", "2"]);
  const page = render(() => (
    <>
      <VariablesPane session={p.session} showMemory={() => {}} />
      <CallStack session={p.session} />
      <Threads session={p.session} />
    </>
  ));
  await p.stops();
  const shown = () => page.textContent ?? "";
  expect(shown()).toContain("work at work.rs:1");

  // From the click, through the run, to the new stop: the old one stays, but only to look at.
  for (const move of [() => act(() => p.session.run.step("next")), p.runs]) {
    move();
    await vi.advanceTimersByTimeAsync(HOLD_MS / 4);
    expect(p.session.frame()).toBeNull();
    expect(p.session.atStop()).toBeNull();
    expect(shown()).toContain("work at work.rs:1");
    expect(shown()).toContain("main");
    expect(page.querySelector("[aria-label='n = 1. Press Enter to change it']")).not.toBeNull();
  }

  await p.stops();
  expect(shown()).toContain("work at work.rs:2");
  expect(page.querySelector("[aria-label='n = 2. Press Enter to change it']")).not.toBeNull();
  expect(p.session.held()).toBe(false);
  p.dispose();
});

test("a program that runs on shows as running, and one that ends shows it at once", async () => {
  const p = program(["1", "2"]);
  const page = render(() => <CallStack session={p.session} />);
  await p.stops();

  act(() => p.session.run.continue());
  p.runs();
  await vi.advanceTimersByTimeAsync(HOLD_MS - 1);
  expect(page.textContent).toContain("work at work.rs:1");
  await vi.advanceTimersByTimeAsync(1);
  expect(page.textContent).toContain("Running.");
  expect(p.session.frames()).toEqual([]);

  await p.stops();
  act(() => p.session.run.continue());
  p.runs();
  p.ends();
  expect(page.textContent).toContain("The program ended.");
  p.dispose();
});

test("steps in a row share one hold, so what is drawn never falls far behind", async () => {
  const p = program(["1", "2", "3", "4"]);
  await p.stops();
  // Each step leaves before its stack arrives.
  for (let step = 0; step < 3; step += 1) {
    act(() => p.session.run.step("next"));
    p.runs();
    await vi.advanceTimersByTimeAsync(HOLD_MS / 2 - 1);
    expect(p.session.held()).toBe(step < 2);
    const arrived = p.stops();
    p.runs();
    await arrived;
  }
  expect(p.session.shownStatus()).toBe("running");
  p.dispose();
});

test("a value is marked changed against the stop before, not one it was only drawn at", async () => {
  const p = program(["1", "2", "2"]);
  const page = render(() => <VariablesPane session={p.session} showMemory={() => {}} />);
  const title = () => page.querySelector("[aria-label^='n = ']")?.getAttribute("title");
  const step = async () => {
    act(() => p.session.run.step("next"));
    p.runs();
    await p.stops();
  };

  await p.stops();
  expect(title()).not.toContain("was");
  await step();
  expect(title()).toContain("was 1");
  expect(page.textContent).not.toContain("Plot");
  // Allow disclosure and action icons, but no inline plot beside the value.
  expect(page.querySelector("svg:not(button svg)")).toBeNull();
  await step();
  expect(title()).not.toContain("was");
  p.dispose();
});

test("run buttons stay lit through a step, and one stop is left only once", async () => {
  const p = program(["1", "2"]);
  const page = render(() => <RunToolbar session={p.session} />);
  const over = () => page.querySelector<HTMLButtonElement>("[title='Step over (F10)']");
  await p.stops();
  const lit = getComputedStyle(over() ?? page).color;

  act(() => over()?.click());
  act(() => over()?.click());
  expect(p.sent.filter((command) => command === "next")).toHaveLength(1);
  p.runs();
  expect(over()?.disabled).toBe(false);
  expect(over()?.getAttribute("aria-disabled")).toBe("true");
  expect(getComputedStyle(over() ?? page).color).toBe(lit);
  expect(p.session.moving()).toBe(true);

  await vi.advanceTimersByTimeAsync(HOLD_MS);
  expect(over()?.disabled).toBe(true);
  await p.stops();
  expect(over()?.getAttribute("aria-disabled")).toBeNull();
  p.dispose();
});

test("a refused step leaves the stop as it was, ready to step again", async () => {
  const p = program(["1"]);
  await p.stops();
  p.refuse("next");
  act(() => p.session.run.step("next"));
  expect(p.session.can.step()).toBe(false);
  await settle();
  expect(p.session.frame()?.line).toBe(1);
  expect(p.session.can.step()).toBe(true);
  p.dispose();
});

test("memory shows what it last read until it has been read again", async () => {
  const p = program(["1", "2"]);
  const page = render(() => (
    <div style={{ height: "300px" }}>
      <MemoryPane session={p.session} />
    </div>
  ));
  await p.stops();
  act(() => p.session.setMemoryAt("0x1000"));
  const byte = () => page.querySelector("#mem-1000")?.textContent;
  await vi.waitFor(() => expect(byte()).toBe("a1"));

  act(() => p.session.run.step("next"));
  p.runs();
  expect(byte()).toBe("a1");
  const arrived = p.stops();
  expect(byte()).toBe("a1");
  await arrived;
  await vi.waitFor(() => expect(byte()).toBe("a2"));

  p.ends();
  expect(byte()).toBe("··");
  p.dispose();
});

test("a step asks each thing once, and lists the program again only when it changed", async () => {
  const p = program(["1", "2", "3"]);
  const [focus, setFocus] = createSignal<Focus>({ src: "", line: 0 });
  render(() => (
    <>
      <VariablesPane session={p.session} showMemory={() => {}} />
      <SourcePane session={p.session} focus={focus} setFocus={setFocus} />
      <ModulesPane session={p.session} />
    </>
  ));
  await p.stops();
  const asked = async (what: () => Promise<void>) => {
    p.sent.length = 0;
    await what();
    return p.sent.toSorted();
  };
  const step = async () => {
    act(() => p.session.run.step("next"));
    p.runs();
    await p.stops();
  };
  const once = ["next", "scopes", "stackTrace", "threads", "variables"];

  expect(await asked(step)).toEqual(once);
  expect(await asked(() => p.says("invalidated"))).toEqual(["scopes", "variables"]);
  await p.says("module");
  expect(await asked(step)).toEqual(["loadedSources", "modules", ...once]);
  p.dispose();
});

test("the run controls say how the program ended, until another starts", async () => {
  const p = program(["1"]);
  const page = render(() => <RunToolbar session={p.session} />);
  const ending = () => page.querySelector("strong")?.textContent;
  await p.stops();
  expect(ending()).toBeUndefined();
  p.ends(2);
  expect(ending()).toBe("Program finished, exit code 2");

  p.starts();
  expect(ending()).toBeUndefined();
  const output = "the program was terminated by SIGSEGV (invalid memory reference)\n";
  await p.says("output", { category: "stdout", output: output.replace("SIGSEGV", "SIGFPE") });
  await p.says("output", { category: "important", output });
  p.ends(139);
  expect(ending()).toBe("Program killed by SIGSEGV");
  p.dispose();
});

test("a launched program that ended can run again, any number of times", async () => {
  const p = program(["1"]);
  const page = render(() => <RunToolbar session={p.session} />);
  const button = (name: string) =>
    [...page.querySelectorAll("button")].find((each) => each.textContent === name);
  const restarts = () => p.sent.filter((command) => command === "restart").length;
  p.starts();
  await p.stops();
  expect(button("Start")).toBeUndefined();
  act(() => p.session.run.continue());
  p.runs();

  for (const run of [1, 2]) {
    p.ends();
    expect(button("Stop")).toBeUndefined();
    expect(p.session.can.stop()).toBe(false);
    // The program takes a moment to start; pressing again meanwhile must not start it twice.
    act(() => button("Start")?.click());
    act(() => button("Start")?.click());
    expect(restarts()).toBe(run);
    p.starts();
    expect(button("Start")).toBeUndefined();
  }

  p.starts("attach");
  p.ends();
  expect(button("Start")).toBeUndefined();
  p.dispose();
});
