import { createEffect, createMemo, createSignal, untrack } from "solid-js";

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
import {
  type LoadedSource,
  type LoadedSourceEvent,
  mergeLoadedSources,
  parseLoadedSources,
} from "./sources";
import { DebuggerError, type Reply, type RequestOptions } from "./transport";

export {
  type ConsoleBreakpoint,
  defaultFrameIndex,
  type ExceptionChoice,
  type ExceptionFilter,
  type Frame,
  frameLocation,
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

/**
 * How long panes go on drawing a stop once the program leaves it. Most steps stop again sooner, so
 * the panes change once, from stop to stop, and do not blink. A longer run shows as running.
 */
export const HOLD_MS = 400;

export type DebugSession = ReturnType<typeof createDebugSession>;

const isAttached = (process: unknown) => isRecord(process) && process.startMethod === "attach";

/** What the debugger prints just before a program that a signal killed exits. */
const KILLED = /^the program was terminated by (\S+)/u;

/**
 * Everything the debugger panes share about one session. Panes ask through `request`, never the
 * socket; `epoch` changes on every stop, so a pane that shows program state refetches on it, with
 * `read`. One that lists what the program is made of refetches on `phase` and `program` instead.
 *
 * Ask the debugger with `status` and `frame`, which are never out of date. Draw with `shownStatus`
 * and `shownFrame`, which keep the last stop on screen through a quick step.
 */
export function createDebugSession(connection: Connection) {
  const [threads, setThreads] = createSignal<Thread[]>([]);
  const [threadId, setThreadId] = createSignal<number | null>(null);
  const [frames, setFrames] = createSignal<Frame[]>([]);
  const [frameIndex, setFrameIndex] = createSignal(0);
  const [framesStop, setFramesStop] = createSignal<number | null>(null);
  const [held, setHeld] = createSignal(false);
  // The stop a step or continue was last sent from. It takes a moment for the program to run.
  const [resumedFrom, setResumedFrom] = createSignal<number | null>(null);
  const [stops, setStops] = createSignal<Stop[]>([]);
  const [output, setOutput] = createSignal<OutputLine[]>([]);
  const [epoch, setEpoch] = createSignal(0);
  const [framePick, pickFrame] = createSignal(0);
  const [stepping, beginStep] = createSignal(0);
  const [program, setProgram] = createSignal(0);
  const [ending, setEnding] = createSignal("");
  const [hits, setHits] = createSignal<ReadonlyMap<number, number>>(new Map());
  const [granularity, setGranularity] = createSignal<Granularity>("line");
  const [core, setCore] = createSignal(false);
  const [attached, setAttached] = createSignal(false);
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
  // The signal that killed the program, if one did.
  let killedBy = "";
  // Modules came or went since the last stop.
  let modulesMoved = false;
  // What the panes asked at this stop, and the answers.
  const answers = new Map<string, Promise<Reply>>();
  // Set while a stop the program left is still drawn.
  let holding: ReturnType<typeof setTimeout> | null = null;

  const status = (): SessionStatus => connection.status();
  /** The status, but the same whether a live program runs or is stopped. */
  const phase = createMemo(() => {
    const now = status();
    return now === "running" || now === "stopped" ? "live" : now;
  });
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

  /** Asks about this stop. Panes that ask the same share one answer, until the epoch moves. */
  const read = (command: string, args: unknown): Promise<Reply> => {
    const question = JSON.stringify([command, args]);
    const known = answers.get(question);
    if (known) {
      return known;
    }
    const answer = request(command, args);
    answers.set(question, answer);
    answer.catch(() => {
      if (answers.get(question) === answer) {
        answers.delete(question);
      }
    });
    return answer;
  };

  const moveEpoch = () => {
    answers.clear();
    setEpoch((now) => now + 1);
  };

  /** Runs a request for a button or key; failures show as a toast rather than throw. */
  const act = (command: string, args?: unknown) => {
    request(command, args).catch(failed);
  };

  // A memo, so what follows the frame does not run again when only the list of stops changed.
  const frame = createMemo((): Frame | null => {
    const stop = stops()[0]?.seq ?? 0;
    if (status() !== "stopped" || framesStop() !== stop) {
      return null;
    }
    return frames()[frameIndex()] ?? null;
  });

  const shownStatus = (): SessionStatus =>
    held() && status() === "running" ? "stopped" : status();

  const shownFrame = (): Frame | null =>
    held() && shownStatus() === "stopped" ? (frames()[frameIndex()] ?? null) : frame();

  /** The stop the debugger can answer about now, or null while the program moves. */
  const atStop = (): number | null =>
    status() === "stopped" && framesStop() === stopSeq ? stopSeq : null;

  const endHold = () => {
    if (holding !== null) {
      clearTimeout(holding);
      holding = null;
      setHeld(false);
    }
  };

  /**
   * Keeps the stop on screen while the program moves on from it. Steps in a row share one hold, so
   * what is drawn is never older than HOLD_MS.
   */
  const hold = () => {
    const drawn = untrack(() => framesStop() === stopSeq && frames().length > 0);
    if (holding !== null || !drawn) {
      return;
    }
    holding = setTimeout(() => {
      endHold();
      if (status() !== "stopped") {
        forgetStop();
      }
    }, HOLD_MS);
    setHeld(true);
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
    endHold();
    return { list, selected };
  };

  const selectThread = (thread: number, index?: number) => {
    // A held list can still be clicked, but its threads are running.
    if (status() !== "stopped") {
      return;
    }
    hold();
    setThreadId(thread);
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

  // Fold a burst into one explorer update per frame. A full snapshot supersedes
  // earlier events, including any still waiting for the next frame.
  let sourceFrame: number | undefined;
  const sourceEvents: LoadedSourceEvent[] = [];
  const discardSourceEvents = () => {
    if (sourceFrame !== undefined) cancelAnimationFrame(sourceFrame);
    sourceFrame = undefined;
    sourceEvents.length = 0;
  };
  const refreshLoadedSources = async () => {
    sourcesAsked += 1;
    const mine = sourcesAsked;
    try {
      const list = parseLoadedSources((await request("loadedSources")).body);
      if (mine === sourcesAsked) {
        discardSourceEvents();
        setLoadedSources(list);
      }
    } catch {
      if (mine === sourcesAsked) {
        discardSourceEvents();
        setLoadedSources([]);
      }
    }
  };

  /**
   * The program stopped. Frames from before are gone, so panes have no frame to ask about until
   * the new stack arrives, and then read it once. A replay, on reconnecting, is a stop already
   * counted.
   */
  const onStopped = async (body: unknown, replay = false) => {
    hold();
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
    if (holding === null) {
      setFrames([]);
      setFrameIndex(0);
    }
    setFramesStop(null);
    setThreadId(thread);
    moveEpoch();
    if (modulesMoved) {
      modulesMoved = false;
      setProgram((now) => now + 1);
    }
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

  /** Answers still on their way are about threads and frames that no longer exist. */
  const leaveStop = () => {
    framesAsked += 1;
    threadsAsked += 1;
    answers.clear();
    setFramesStop(null);
  };

  /** Nothing of the last stop is left to draw. */
  const forgetStop = () => {
    leaveStop();
    endHold();
    setThreads([]);
    setFrames([]);
    setThreadId(null);
    setFrameIndex(0);
  };

  /** The program runs. The epoch moves at the next stop, so it counts stops and changes, not runs. */
  const onContinued = () => {
    hold();
    if (holding === null) {
      forgetStop();
    } else {
      leaveStop();
    }
  };

  /** The program is gone, or another took its place. */
  const clearProgramState = () => {
    forgetStop();
    sourcesAsked += 1;
    discardSourceEvents();
    setLoadedSources([]);
    moveEpoch();
    setProgram((now) => now + 1);
    setResumedFrom(null);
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
          setAttached(isAttached(body));
          killedBy = "";
          setEnding("");
          moveEpoch();
          setProgram((now) => now + 1);
          break;
        case "module":
          modulesMoved = true;
          break;
        case "continued":
          onContinued();
          break;
        // An assignment from any page changes what every value pane shows; frames stay.
        case "invalidated":
          moveEpoch();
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
            const category = str(body.category, "console");
            pushOutput(category, str(body.output));
            if (category === "important") {
              killedBy = KILLED.exec(str(body.output))?.[1] ?? killedBy;
            }
          }
          break;
        case "breakpoint":
          if (isRecord(body) && isRecord(body.breakpoint)) {
            breakpoints.handleBreakpointEvent(str(body.reason, "changed"), body.breakpoint);
          }
          break;
        case "loadedSource":
          if (isRecord(body) && isRecord(body.source)) {
            sourceEvents.push({ reason: str(body.reason), source: body.source });
            sourceFrame ??= requestAnimationFrame(() => {
              sourceFrame = undefined;
              const events = sourceEvents.splice(0);
              setLoadedSources((now) => mergeLoadedSources(now, events));
            });
          }
          break;
        case "exited":
          if (killedBy !== "") {
            setEnding(`Program killed by ${killedBy}`);
          } else if (isRecord(body) && typeof body.exitCode === "number") {
            setEnding(`Program finished, exit code ${body.exitCode}`);
          }
          clearProgramState();
          break;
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
      setAttached(isAttached(state.hello.process));
      setCapabilities(state.hello.capabilities);
      breakpoints.adopt(parseShared(state.hello.breakpoints));
      setProgram((now) => now + 1);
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
      discardSourceEvents();
      if (holding !== null) {
        clearTimeout(holding);
      }
    };
  });

  // What each run control may do now. A core dump cannot run, so only Stop, which closes it,
  // works on one; a viewer can do none of it.
  const live = () => canControl() && !core();
  const allowed = (now: () => SessionStatus) => ({
    start: () => live() && now() === "loaded",
    continue: () => live() && now() === "stopped",
    pause: () => live() && now() === "running",
    step: () => live() && now() === "stopped" && threadId() !== null,
    restart: () => live() && now() !== "idle",
    /** Only a program the debugger launched can run again once it has ended. */
    again: () => live() && now() === "ended" && !attached(),
    stop: () => canControl() && now() !== "idle" && now() !== "ended",
  });
  const offered = allowed(shownStatus);
  // One stop is left once: a second key press before the program runs would only be refused.
  const resuming = () => resumedFrom() !== null && resumedFrom() === (stops()[0]?.seq ?? 0);
  const strict = allowed(status);
  const can: typeof strict = {
    ...strict,
    continue: () => strict.continue() && !resuming(),
    step: () => strict.step() && !resuming(),
    again: () => strict.again() && !resuming(),
  };

  /** Sends a run request if it is allowed now, and says whether it did. */
  const runIf =
    (ready: () => boolean, command: string, args: () => unknown, resumes = false) =>
    () => {
      if (!ready()) {
        return false;
      }
      const prevStop = framesStop();
      if (resumes) {
        hold();
        // Drop the current frame reference before resuming so value panes never query a
        // frame ID that the debugger is about to invalidate.
        setFramesStop(null);
        setResumedFrom(stopSeq);
      }
      request(command, args()).catch((error: unknown) => {
        if (resumes) {
          setResumedFrom(null);
        }
        if (resumes && status() === "stopped" && framesStop() === null) {
          setFramesStop(prevStop);
          endHold();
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
    step: (kind: "next" | "stepIn" | "stepOut") => {
      if (can.step()) beginStep((n) => n + 1);
      return runIf(
        can.step,
        kind,
        () => ({ threadId: threadId(), granularity: granularity() }),
        true,
      )();
    },
    restart: runIf(can.restart, "restart", () => ({}), true),
    again: runIf(can.again, "restart", () => ({}), true),
    // The debugger decides: it ends a program it launched and lets go of one it attached to.
    stop: runIf(can.stop, "disconnect", () => ({}), true),
    start: runIf(can.start, "configurationDone", () => ({})),
  };

  return {
    connection,
    status,
    shownStatus,
    /** A core dump: read its state, never run it. */
    core,
    canControl,
    request,
    read,
    act,
    epoch,
    phase,
    /** How the program ended, once it has and this page saw it. */
    ending: () => (status() === "ended" ? ending() : ""),
    /** Changes when the program does, or its modules have at a stop. */
    program,
    threads,
    threadId,
    selectThread,
    frames,
    frameIndex,
    stepping,
    framePick,
    selectFrame: (index: number) => {
      // A held stack can still be clicked, but its frames are gone.
      if (frame() !== null) {
        pickFrame((n) => n + 1);
        setFrameIndex(index);
      }
    },
    frame,
    shownFrame,
    /** The last stop is still drawn, though the program has left it. */
    held,
    stops,
    atStop,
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
    /** The program runs, or is about to. */
    moving: () => live() && (status() === "running" || resuming()),
    /** What the run buttons draw as allowed, so a quick step does not dim and relight them. */
    offered,
    run,
  };
}
