import { createEffect, createSignal, untrack } from "solid-js";

import { isRecord } from "../api";
import { toast } from "../ui/Toast";
import { createBreakpointsStore } from "./breakpointsStore";
import { type Connection, isCoreDump } from "./connection";
import type { SessionStatus } from "./protocol";
import {
  defaultFrameIndex,
  type Frame,
  frameWhere,
  type Granularity,
  type OutputLine,
  parseFrames,
  parseShared,
  parseThreads,
  type Stop,
  str,
  type Thread,
} from "./sessionTypes";
import { type LoadedSource, mergeLoadedSource, parseLoadedSources } from "./sources";
import { DebuggerError, type Reply, type RequestOptions } from "./transport";

export {
  type ConsoleBreakpoint,
  defaultFrameIndex,
  type ExceptionChoice,
  type ExceptionFilter,
  type Frame,
  frameWhere,
  type FunctionBreakpoint,
  type Granularity,
  type InstructionBreakpoint,
  leadingSubtleCount,
  type LineBreakpoint,
  type OutputLine,
  parseFilters,
  parseFrames,
  parseShared,
  parseThreads,
  type SharedBreakpoints,
  type Source,
  sourceKey,
  type Stop,
  type Thread,
  type Watchpoint,
} from "./sessionTypes";
export type { LoadedSource } from "./sources";

const failed = (error: unknown) =>
  toast({ message: error instanceof Error ? error.message : String(error), tone: "err" });

const WATCH_KEY = "microscope.debug.watch";

function loadWatches(): string[] {
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(WATCH_KEY) ?? "[]");
    return Array.isArray(saved) ? saved.filter((each) => typeof each === "string") : [];
  } catch {
    return [];
  }
}

/** Keeps the history short enough to render without a virtual list. */
const MOST_STOPS = 200;
const MOST_OUTPUT = 5_000;

export type DebugSession = ReturnType<typeof createDebugSession>;

/**
 * Everything the debugger panes share about one session. Panes ask through `request`, never the
 * socket; `epoch` changes on every stop, so a pane that shows program state refetches on it.
 */
export function createDebugSession(connection: Connection) {
  const [threads, setThreads] = createSignal<Thread[]>([]);
  const [threadId, setThreadId] = createSignal<number | null>(null);
  const [frames, setFrames] = createSignal<Frame[]>([]);
  const [frameIndex, setFrameIndex] = createSignal(0);
  const [framesStop, setFramesStop] = createSignal<number | null>(null);
  const [stops, setStops] = createSignal<Stop[]>([]);
  const [output, setOutput] = createSignal<OutputLine[]>([]);
  const [epoch, setEpoch] = createSignal(0);
  const [hits, setHits] = createSignal<ReadonlyMap<number, number>>(new Map());
  const [granularity, setGranularity] = createSignal<Granularity>("line");
  const [core, setCore] = createSignal(false);
  const [watches, setWatches] = createSignal<readonly string[]>(loadWatches());
  const [capabilities, setCapabilities] = createSignal<unknown>(null);
  const [loadedSources, setLoadedSources] = createSignal<readonly LoadedSource[]>([]);
  // Every ask moves the Memory pane, even to the address it already shows.
  const [memoryAt, setMemoryAt] = createSignal("", { equals: false });
  let stopSeq = 0;
  let outputSeq = 0;
  // The latest stack, thread, and source asks; an answer to an older one is stale and dropped.
  let framesAsked = 0;
  let threadsAsked = 0;
  let sourcesAsked = 0;

  const status = (): SessionStatus => connection.status();
  const canControl = () => {
    const state = connection.state();
    return state.kind === "open" && state.hello.role === "control";
  };

  const request = (command: string, args?: unknown, options?: RequestOptions): Promise<Reply> => {
    const transport = untrack(connection.transport);
    if (!transport) {
      return Promise.reject(new DebuggerError("closed", "not connected to the debug session"));
    }
    return transport.request(command, args, options);
  };

  /** Runs a request for a button or key; failures show as a toast rather than throw. */
  const act = (command: string, args?: unknown) => {
    request(command, args).catch(failed);
  };

  const frame = (): Frame | null => {
    const stop = stops()[0]?.seq ?? 0;
    if (status() !== "stopped" || framesStop() !== stop) {
      return null;
    }
    return frames()[frameIndex()] ?? null;
  };

  const breakpoints = createBreakpointsStore({
    canControl,
    capabilities,
    frame,
    request,
    failed,
  });

  /** Loads a thread's stack, unless another load starts first. Null when this one is stale. */
  const loadFrames = async (
    thread: number,
    pick: (list: Frame[]) => number = defaultFrameIndex,
  ): Promise<{ list: Frame[]; selected: number } | null> => {
    framesAsked += 1;
    const mine = framesAsked;
    const targetStop = stopSeq;
    let list: Frame[] = [];
    try {
      list = parseFrames((await request("stackTrace", { threadId: thread, levels: 200 })).body);
    } catch {
      // An empty stack says it could not be read.
    }
    if (mine !== framesAsked || targetStop !== stopSeq || status() !== "stopped") {
      return null;
    }
    const selected = pick(list);
    setFrameIndex(selected);
    setFrames(list);
    setFramesStop(targetStop);
    return { list, selected };
  };

  const selectThread = (thread: number, index?: number) => {
    setThreadId(thread);
    setFrameIndex(index ?? 0);
    setFrames([]);
    setFramesStop(null);
    loadFrames(thread, index === undefined ? defaultFrameIndex : () => index).catch(() => {});
  };

  const refreshThreads = async () => {
    threadsAsked += 1;
    const mine = threadsAsked;
    const list = parseThreads((await request("threads")).body);
    if (mine === threadsAsked) {
      setThreads(list);
    }
  };

  const refreshLoadedSources = async () => {
    sourcesAsked += 1;
    const mine = sourcesAsked;
    try {
      const list = parseLoadedSources((await request("loadedSources")).body);
      if (mine === sourcesAsked) {
        setLoadedSources(list);
      }
    } catch {
      if (mine === sourcesAsked) {
        setLoadedSources([]);
      }
    }
  };

  /**
   * The program stopped. Frames from before are gone, so panes see no frame until the new
   * stack arrives, and then read it once. A replay, on reconnecting, is a stop already counted.
   */
  const onStopped = async (body: unknown, replay = false) => {
    const event = isRecord(body) ? body : {};
    const thread = typeof event.threadId === "number" ? event.threadId : threadId();
    const ids = Array.isArray(event.hitBreakpointIds)
      ? event.hitBreakpointIds.filter((id): id is number => typeof id === "number")
      : [];
    if (ids.length > 0 && !replay) {
      setHits((now) => {
        const next = new Map(now);
        for (const id of ids) {
          next.set(id, (next.get(id) ?? 0) + 1);
        }
        return next;
      });
    }
    let stop: Stop | null = null;
    if (!replay || stops().length === 0) {
      stopSeq += 1;
      stop = {
        seq: stopSeq,
        reason: str(event.reason, "pause"),
        threadId: thread,
        description: str(event.description) || str(event.text),
        hitBreakpointIds: ids,
        where: "",
        at: new Date(),
      };
      const added = stop;
      setStops((now) => [added, ...now].slice(0, MOST_STOPS));
    }
    setFrames([]);
    setFramesStop(null);
    setThreadId(thread);
    setFrameIndex(0);
    setEpoch((now) => now + 1);
    const [, loaded] = await Promise.all([
      refreshThreads().catch(() => {}),
      thread === null ? null : loadFrames(thread),
    ]);
    const top = loaded?.list[loaded.selected];
    if (top && stop) {
      const seq = stop.seq;
      setStops((now) =>
        now.map((each) => (each.seq === seq ? { ...each, where: frameWhere(top) } : each)),
      );
    }
  };

  /**
   * The program runs: its threads and frames no longer exist. The epoch moves at the next stop,
   * so it counts stops and changes, not runs.
   */
  const forgetStop = () => {
    framesAsked += 1;
    threadsAsked += 1;
    setThreads([]);
    setFrames([]);
    setFramesStop(null);
    setThreadId(null);
    setFrameIndex(0);
  };

  /** The program is gone, or another took its place. */
  const clearProgramState = () => {
    forgetStop();
    sourcesAsked += 1;
    setLoadedSources([]);
    setEpoch((now) => now + 1);
  };

  const pushOutput = (category: string, text: string) => {
    outputSeq += 1;
    const line = { seq: outputSeq, category, text };
    setOutput((now) => (now.length >= MOST_OUTPUT ? [...now.slice(1), line] : [...now, line]));
  };

  const saveWatches = (next: readonly string[]) => {
    setWatches(next);
    try {
      localStorage.setItem(WATCH_KEY, JSON.stringify(next));
    } catch {
      // A private window may refuse storage; the list still lasts the page.
    }
  };

  // Listen to whichever transport the connection has; a new one (after a page reload of the
  // connection) gets the listeners again and the old one loses them.
  createEffect(connection.transport, (transport) => {
    if (!transport) {
      return;
    }
    const offEvent = transport.onEvent((event, body) => {
      switch (event) {
        case "stopped":
          onStopped(body).catch(() => {});
          break;
        case "process":
          setCore(isCoreDump(body));
          setEpoch((now) => now + 1);
          break;
        case "continued":
          forgetStop();
          break;
        // An assignment from any page changes what every value pane shows; frames stay.
        case "invalidated":
          setEpoch((now) => now + 1);
          break;
        case "capabilities":
          if (isRecord(body)) {
            setCapabilities(body.capabilities);
          }
          break;
        case "thread":
          if (status() === "stopped") {
            refreshThreads().catch(() => {});
          }
          break;
        case "output":
          if (isRecord(body)) {
            pushOutput(str(body.category, "console"), str(body.output));
          }
          break;
        case "breakpoint":
          if (isRecord(body) && isRecord(body.breakpoint)) {
            breakpoints.handleBreakpointEvent(str(body.reason, "changed"), body.breakpoint);
          }
          break;
        case "loadedSource":
          if (isRecord(body) && isRecord(body.source)) {
            setLoadedSources((now) => mergeLoadedSource(now, str(body.reason), body.source));
          }
          break;
        case "exited":
        case "terminated":
          clearProgramState();
          break;
        case "microscope/breakpoints": {
          // Our own publish comes back too; it is what we already have.
          const self = transport.state();
          const from = isRecord(body) ? body.client : null;
          if (!(self.kind === "open" && from === self.hello.client) && isRecord(body)) {
            breakpoints.adopt(parseShared(body.breakpoints));
          }
          break;
        }
        case "microscope/sessionEnded":
          // A new session starts with no breakpoints, so the list starts over too.
          breakpoints.adopt({
            lines: [],
            functions: [],
            instructions: [],
            watchpoints: [],
            console: [],
            exceptions: null,
          });
          setCore(false);
          clearProgramState();
          break;
        default:
      }
    });
    // A page that opens on a stopped program, or reconnects to one, shows where it is.
    let greeted = false;
    const catchUp = (state: ReturnType<typeof transport.state>) => {
      if (state.kind !== "open") {
        return;
      }
      setCore(isCoreDump(state.hello.process));
      setCapabilities(state.hello.capabilities);
      breakpoints.adopt(parseShared(state.hello.breakpoints));
      if (state.hello.status === "stopped") {
        onStopped(state.hello.stop, greeted).catch(() => {});
      } else if (greeted) {
        clearProgramState();
      }
      greeted = true;
    };
    const offState = transport.onState(catchUp);
    catchUp(transport.state());
    return () => {
      offEvent();
      offState();
    };
  });

  // What each run control may do now. A core dump cannot run, so only Stop, which closes it,
  // works on one; a viewer can do none of it.
  const live = () => canControl() && !core();
  const can = {
    start: () => live() && status() === "loaded",
    continue: () => live() && status() === "stopped",
    pause: () => live() && status() === "running",
    step: () => live() && status() === "stopped" && threadId() !== null,
    restart: () => live() && status() !== "idle",
    stop: () => canControl() && status() !== "idle",
  };

  /** Sends a run request if it is allowed now, and says whether it did. */
  const runIf =
    (allowed: () => boolean, command: string, args: () => unknown, resumes = false) =>
    () => {
      if (!allowed()) {
        return false;
      }
      const prevStop = framesStop();
      if (resumes) {
        // Drop the current frame reference before resuming so value panes never query a
        // frame ID that the debugger is about to invalidate.
        setFramesStop(null);
      }
      request(command, args()).catch((error: unknown) => {
        if (resumes && status() === "stopped" && framesStop() === null) {
          setFramesStop(prevStop);
        }
        failed(error);
      });
      return true;
    };

  const run = {
    continue: runIf(
      can.continue,
      "continue",
      () => {
        const id = threadId();
        return id === null ? {} : { threadId: id };
      },
      true,
    ),
    pause: runIf(can.pause, "pause", () => {
      const id = threadId() ?? threads()[0]?.id;
      return id === undefined ? {} : { threadId: id };
    }),
    step: (kind: "next" | "stepIn" | "stepOut") =>
      runIf(can.step, kind, () => ({ threadId: threadId(), granularity: granularity() }), true)(),
    restart: runIf(can.restart, "restart", () => ({}), true),
    // The debugger decides: it ends a program it launched and lets go of one it attached to.
    stop: runIf(can.stop, "disconnect", () => ({}), true),
    start: runIf(can.start, "configurationDone", () => ({})),
  };

  return {
    connection,
    status,
    /** A core dump: read its state, never run it. */
    core,
    canControl,
    request,
    act,
    epoch,
    threads,
    threadId,
    selectThread,
    frames,
    frameIndex,
    selectFrame: (index: number) => setFrameIndex(index),
    frame,
    stops,
    output,
    clearOutput: () => setOutput([]),
    lines: breakpoints.lines,
    sources: breakpoints.sources,
    loadedSources,
    refreshLoadedSources,
    toggleLine: breakpoints.toggleLine,
    editLine: breakpoints.editLine,
    functions: breakpoints.functions,
    addFunction: breakpoints.addFunction,
    editFunction: breakpoints.editFunction,
    removeFunction: breakpoints.removeFunction,
    instructions: breakpoints.instructions,
    toggleInstruction: breakpoints.toggleInstruction,
    consoleBreakpoints: breakpoints.consoleBreakpoints,
    removeConsoleBreakpoint: breakpoints.removeConsoleBreakpoint,
    filters: breakpoints.filters,
    exceptionChoices: breakpoints.exceptionChoices,
    editException: breakpoints.editException,
    watches,
    addWatch: (expression: string) => {
      const trimmed = expression.trim();
      if (trimmed !== "" && !watches().includes(trimmed)) {
        saveWatches([...watches(), trimmed]);
      }
    },
    removeWatch: (expression: string) =>
      saveWatches(watches().filter((each) => each !== expression)),
    /** Where the Memory pane looks: an address or an expression. */
    memoryAt,
    setMemoryAt,
    watchpoints: breakpoints.watchpoints,
    watch: breakpoints.watch,
    unwatch: breakpoints.unwatch,
    hits,
    granularity,
    setGranularity,
    can,
    run,
  };
}
