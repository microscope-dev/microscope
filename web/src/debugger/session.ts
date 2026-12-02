import { createEffect, createSignal, flush } from "solid-js";

import { isRecord } from "../api";
import { toast } from "../ui/Toast";
import { type Connection, isCoreDump } from "./connection";
import type { SessionStatus } from "./protocol";
import { DebuggerError, type Reply } from "./transport";

export interface Source {
  name?: string;
  path?: string;
}

export interface Thread {
  id: number;
  name: string;
  /** Runtime tasks (Tokio, Go, Node) come back beside OS threads; the server says which. */
  kind: "thread" | "task";
}

export interface Frame {
  id: number;
  name: string;
  line: number;
  column: number;
  source: Source | null;
  pc: string | null;
  /** Frames without code of their own, such as libc's, that the stack shows dimmed. */
  subtle: boolean;
}

export interface Stop {
  /** Counts stops in this session, so the history has a stable key. */
  seq: number;
  reason: string;
  threadId: number | null;
  description: string;
  hitBreakpointIds: readonly number[];
  /** Where the stopped thread was, once its stack is known. */
  where: string;
  at: Date;
}

export interface OutputLine {
  seq: number;
  category: string;
  text: string;
}

export interface LineBreakpoint {
  line: number;
  enabled: boolean;
  condition: string;
  hitCondition: string;
  /** What the debugger made of it: its id, and whether it bound to code. */
  id: number | null;
  verified: boolean;
  message: string;
}

export interface FunctionBreakpoint {
  name: string;
  enabled: boolean;
  condition: string;
  id: number | null;
  verified: boolean;
  message: string;
}

export interface Watchpoint {
  dataId: string;
  label: string;
  accessType: "write" | "readWrite";
  id: number | null;
  verified: boolean;
  message: string;
}

export interface InstructionBreakpoint {
  address: string;
  id: number | null;
  verified: boolean;
  message: string;
}

export type Granularity = "line" | "instruction";

interface Bound {
  id: number | null;
  verified: boolean;
  message: string;
}

/** What the debugger answered for one breakpoint, or unbound when it did not answer for it. */
function bind<T extends Bound>(each: T, result: unknown): T {
  if (!isRecord(result)) {
    return { ...each, id: null, verified: false };
  }
  return {
    ...each,
    id: typeof result.id === "number" ? result.id : null,
    verified: result.verified === true,
    message: str(result.message),
  };
}

const answers = (reply: Reply): unknown[] =>
  isRecord(reply.body) && Array.isArray(reply.body.breakpoints) ? reply.body.breakpoints : [];

const freshLine = (line: number): LineBreakpoint => ({
  line,
  enabled: true,
  condition: "",
  hitCondition: "",
  id: null,
  verified: false,
  message: "",
});

const byLine = (a: LineBreakpoint, b: LineBreakpoint) => a.line - b.line;

/** A signal or exception filter, as the debugger offers it in its capabilities. */
export interface ExceptionFilter {
  filter: string;
  label: string;
  description: string;
  default: boolean;
  supportsCondition: boolean;
  conditionDescription: string;
}

/** What a page chose for one filter. */
export interface ExceptionChoice {
  filter: string;
  enabled: boolean;
  condition: string;
  verified: boolean;
  message: string;
}

export function parseFilters(capabilities: unknown): ExceptionFilter[] {
  const list =
    isRecord(capabilities) && Array.isArray(capabilities.exceptionBreakpointFilters)
      ? capabilities.exceptionBreakpointFilters
      : [];
  return list
    .filter((each) => isRecord(each) && typeof each.filter === "string")
    .map((each) => ({
      filter: String(each.filter),
      label: str(each.label, String(each.filter)),
      description: str(each.description),
      default: each.default === true,
      supportsCondition: each.supportsCondition === true,
      conditionDescription: str(each.conditionDescription),
    }));
}

/** The breakpoint list the hub keeps for the session, as a controller's page last published it. */
export interface SharedBreakpoints {
  lines: { source: Source; breakpoints: LineBreakpoint[] }[];
  functions: FunctionBreakpoint[];
  instructions: InstructionBreakpoint[];
  watchpoints: Watchpoint[];
  /** Null until someone changes a filter: the debugger's defaults apply. */
  exceptions: ExceptionChoice[] | null;
}

const records = (value: unknown): Record<string, unknown>[] =>
  Array.isArray(value) ? value.filter((each) => isRecord(each)) : [];

const idOf = (each: Record<string, unknown>) => (typeof each.id === "number" ? each.id : null);

/** Reads a published list. Anything malformed is dropped rather than trusted. */
export function parseShared(value: unknown): SharedBreakpoints | null {
  if (!isRecord(value)) {
    return null;
  }
  return {
    lines: records(value.lines).flatMap((group) => {
      const source = parseSource(group.source);
      if (!source || sourceKey(source) === "") {
        return [];
      }
      const breakpoints = records(group.breakpoints)
        .filter((each) => typeof each.line === "number" && each.line > 0)
        .map((each) => ({
          line: Number(each.line),
          enabled: each.enabled !== false,
          condition: str(each.condition),
          hitCondition: str(each.hitCondition),
          id: idOf(each),
          verified: each.verified === true,
          message: str(each.message),
        }));
      return [{ source, breakpoints }];
    }),
    functions: records(value.functions)
      .filter((each) => typeof each.name === "string" && each.name !== "")
      .map((each) => ({
        name: String(each.name),
        enabled: each.enabled !== false,
        condition: str(each.condition),
        id: idOf(each),
        verified: each.verified === true,
        message: str(each.message),
      })),
    instructions: records(value.instructions)
      .filter((each) => typeof each.address === "string")
      .map((each) => ({
        address: String(each.address),
        id: idOf(each),
        verified: each.verified === true,
        message: str(each.message),
      })),
    watchpoints: records(value.watchpoints)
      .filter((each) => typeof each.dataId === "string")
      .map((each) => ({
        dataId: String(each.dataId),
        label: str(each.label, String(each.dataId)),
        accessType: each.accessType === "readWrite" ? "readWrite" : "write",
        id: idOf(each),
        verified: each.verified === true,
        message: str(each.message),
      })),
    exceptions: Array.isArray(value.exceptions)
      ? records(value.exceptions)
          .filter((each) => typeof each.filter === "string")
          .map((each) => ({
            filter: String(each.filter),
            enabled: each.enabled === true,
            condition: str(each.condition),
            verified: each.verified !== false,
            message: str(each.message),
          }))
      : null,
  };
}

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

const num = (value: unknown, fallback = 0) => (typeof value === "number" ? value : fallback);
const str = (value: unknown, fallback = "") => (typeof value === "string" ? value : fallback);

function parseSource(value: unknown): Source | null {
  if (!isRecord(value)) {
    return null;
  }
  return {
    ...(typeof value.name === "string" ? { name: value.name } : {}),
    ...(typeof value.path === "string" ? { path: value.path } : {}),
  };
}

export function parseFrames(body: unknown): Frame[] {
  const frames = isRecord(body) && Array.isArray(body.stackFrames) ? body.stackFrames : [];
  return frames
    .filter((frame) => isRecord(frame))
    .map((frame) => ({
      id: num(frame.id),
      name: str(frame.name, "?"),
      line: num(frame.line),
      column: num(frame.column),
      source: parseSource(frame.source),
      pc:
        typeof frame.instructionPointerReference === "string"
          ? frame.instructionPointerReference
          : null,
      subtle: frame.presentationHint === "subtle",
    }));
}

export function parseThreads(body: unknown): Thread[] {
  const threads = isRecord(body) && Array.isArray(body.threads) ? body.threads : [];
  return threads
    .filter((thread) => isRecord(thread))
    .map((thread) => ({
      id: num(thread.id),
      name: str(thread.name),
      kind: thread.kind === "task" ? "task" : "thread",
    }));
}

/** Where a frame is, as people read it: `parse_json · batch.rs:142`. */
export function frameWhere(frame: Frame): string {
  const file = frame.source?.name ?? frame.source?.path?.split("/").at(-1);
  return file && frame.line > 0 ? `${frame.name} · ${file}:${frame.line}` : frame.name;
}

export const sourceKey = (source: Source) => source.path ?? source.name ?? "";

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
  const [stops, setStops] = createSignal<Stop[]>([]);
  const [output, setOutput] = createSignal<OutputLine[]>([]);
  const [epoch, setEpoch] = createSignal(0);
  const [lines, setLines] = createSignal<ReadonlyMap<string, readonly LineBreakpoint[]>>(new Map());
  const [sources, setSources] = createSignal<ReadonlyMap<string, Source>>(new Map());
  const [functions, setFunctions] = createSignal<readonly FunctionBreakpoint[]>([]);
  const [watchpoints, setWatchpoints] = createSignal<readonly Watchpoint[]>([]);
  const [hits, setHits] = createSignal<ReadonlyMap<number, number>>(new Map());
  const [granularity, setGranularity] = createSignal<Granularity>("line");
  const [core, setCore] = createSignal(false);
  const [instructions, setInstructions] = createSignal<readonly InstructionBreakpoint[]>([]);
  const [exceptions, setExceptions] = createSignal<readonly ExceptionChoice[] | null>(null);
  const [watches, setWatches] = createSignal<readonly string[]>(loadWatches());
  // Every ask moves the Memory pane, even to the address it already shows.
  const [memoryAt, setMemoryAt] = createSignal("", { equals: false });
  let stopSeq = 0;
  let outputSeq = 0;

  const status = (): SessionStatus => connection.status();
  const canControl = () => {
    const state = connection.state();
    return state.kind === "open" && state.hello.role === "control";
  };

  const request = (command: string, args?: unknown): Promise<Reply> => {
    const transport = connection.transport();
    if (!transport) {
      return Promise.reject(new DebuggerError("closed", "not connected to the debug session"));
    }
    return transport.request(command, args);
  };

  /** Runs a request for a button or key; failures show as a toast rather than throw. */
  const act = (command: string, args?: unknown) => {
    request(command, args).catch((error: unknown) => {
      toast({ message: error instanceof Error ? error.message : String(error), tone: "err" });
    });
  };

  const frame = (): Frame | null => frames()[frameIndex()] ?? null;

  const loadFrames = async (thread: number) => {
    const reply = await request("stackTrace", { threadId: thread, levels: 200 });
    if (threadId() === thread) {
      setFrames(parseFrames(reply.body));
    }
  };

  const selectThread = (thread: number, index = 0) => {
    setThreadId(thread);
    setFrameIndex(index);
    setFrames([]);
    loadFrames(thread).catch(() => setFrames([]));
  };

  const refreshThreads = async () => {
    setThreads(parseThreads((await request("threads")).body));
  };

  const onStopped = async (body: unknown) => {
    const event = isRecord(body) ? body : {};
    const thread = typeof event.threadId === "number" ? event.threadId : threadId();
    const ids = Array.isArray(event.hitBreakpointIds)
      ? event.hitBreakpointIds.filter((id): id is number => typeof id === "number")
      : [];
    if (ids.length > 0) {
      setHits((now) => {
        const next = new Map(now);
        for (const id of ids) {
          next.set(id, (next.get(id) ?? 0) + 1);
        }
        return next;
      });
    }
    stopSeq += 1;
    const stop: Stop = {
      seq: stopSeq,
      reason: str(event.reason, "pause"),
      threadId: thread,
      description: str(event.description) || str(event.text),
      hitBreakpointIds: ids,
      where: "",
      at: new Date(),
    };
    setStops((now) => [stop, ...now].slice(0, MOST_STOPS));
    setEpoch((now) => now + 1);
    await refreshThreads().catch(() => {});
    if (thread !== null) {
      setThreadId(thread);
      setFrameIndex(0);
      await loadFrames(thread).catch(() => setFrames([]));
      const top = frames()[0];
      if (top) {
        setStops((now) =>
          now.map((each) => (each.seq === stop.seq ? { ...each, where: frameWhere(top) } : each)),
        );
      }
    }
  };

  const clearProgramState = () => {
    setThreads([]);
    setFrames([]);
    setThreadId(null);
    setFrameIndex(0);
    setEpoch((now) => now + 1);
  };

  const pushOutput = (category: string, text: string) => {
    outputSeq += 1;
    const line = { seq: outputSeq, category, text };
    setOutput((now) => (now.length >= MOST_OUTPUT ? [...now.slice(1), line] : [...now, line]));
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
        // An assignment from any page changes what every value pane shows.
        case "continued":
        case "invalidated":
          setEpoch((now) => now + 1);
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
            updateBreakpoint(body.breakpoint);
          }
          break;
        case "exited":
        case "terminated":
        case "microscope/breakpoints": {
          // Our own publish comes back too; it is what we already have.
          const self = transport.state();
          const from = isRecord(body) ? body.client : null;
          if (!(self.kind === "open" && from === self.hello.client) && isRecord(body)) {
            adopt(parseShared(body.breakpoints));
          }
          break;
        }
        case "microscope/sessionEnded":
          // A new session starts with no breakpoints, so the list starts over too.
          adopt({ lines: [], functions: [], instructions: [], watchpoints: [], exceptions: null });
          setCore(false);
          clearProgramState();
          break;
        default:
      }
    });
    // A page that opens on a stopped program, or reconnects to one, shows where it is.
    const catchUp = (state: ReturnType<typeof transport.state>) => {
      if (state.kind === "open") {
        setCore(isCoreDump(state.hello.process));
        adopt(parseShared(state.hello.breakpoints));
      }
      if (state.kind === "open" && state.hello.status === "stopped") {
        onStopped(state.hello.stop).catch(() => {});
      }
    };
    const offState = transport.onState(catchUp);
    catchUp(transport.state());
    return () => {
      offEvent();
      offState();
    };
  });

  // Breakpoints. The page owns the list; each change resends one source's or kind's set.

  /** Tells the hub, and so every other page, the list as it stands now. */
  const publish = async () => {
    if (!canControl()) {
      return;
    }
    flush();
    const shared: SharedBreakpoints = {
      lines: [...lines()].flatMap(([key, breakpoints]) => {
        const source = sources().get(key);
        return source ? [{ source, breakpoints: [...breakpoints] }] : [];
      }),
      functions: [...functions()],
      instructions: [...instructions()],
      watchpoints: [...watchpoints()],
      exceptions: exceptions() === null ? null : [...(exceptions() ?? [])],
    };
    await request("microscope/breakpoints", shared);
  };

  const adopt = (shared: SharedBreakpoints | null) => {
    if (!shared) {
      return;
    }
    setSources(new Map(shared.lines.map(({ source }) => [sourceKey(source), source])));
    setLines(
      new Map(shared.lines.map(({ source, breakpoints }) => [sourceKey(source), breakpoints])),
    );
    setFunctions(shared.functions);
    setInstructions(shared.instructions);
    setWatchpoints(shared.watchpoints);
    setExceptions(shared.exceptions);
  };

  const filters = (): ExceptionFilter[] => {
    const state = connection.state();
    return state.kind === "open" ? parseFilters(state.hello.capabilities) : [];
  };

  /** The choices in force: the page's own, or the debugger's defaults. */
  const exceptionChoices = (): readonly ExceptionChoice[] =>
    exceptions() ??
    filters().map((each) => ({
      filter: each.filter,
      enabled: each.default,
      condition: "",
      verified: true,
      message: "",
    }));

  const sendExceptions = async (all: readonly ExceptionChoice[]) => {
    const active = all.filter((each) => each.enabled);
    const reply = await request("setExceptionBreakpoints", {
      filters: [],
      filterOptions: active.map((each) => ({
        filterId: each.filter,
        ...(each.condition ? { condition: each.condition } : {}),
      })),
    });
    const answered = answers(reply);
    setExceptions(
      all.map((each) => {
        const result = answered[active.findIndex((sent) => sent.filter === each.filter)];
        return isRecord(result)
          ? { ...each, verified: result.verified !== false, message: str(result.message) }
          : { ...each, verified: true, message: "" };
      }),
    );
    await publish();
  };

  const editException = (filter: string, change: Partial<ExceptionChoice>) => {
    const next = [...exceptionChoices()];
    const at = next.findIndex((each) => each.filter === filter);
    const found = next[at];
    if (found) {
      next[at] = { ...found, ...change };
    }
    setExceptions(next);
    sendExceptions(next).catch((error: unknown) =>
      toast({ message: error instanceof Error ? error.message : String(error), tone: "err" }),
    );
  };

  const saveWatches = (next: readonly string[]) => {
    setWatches(next);
    try {
      localStorage.setItem(WATCH_KEY, JSON.stringify(next));
    } catch {
      // A private window may refuse storage; the list still lasts the page.
    }
  };

  // Solid applies a signal write at the next flush, not at once, so every sender takes the list
  // it sends rather than reading back a signal it just set.
  const sendLines = async (source: Source, all: readonly LineBreakpoint[]) => {
    const key = sourceKey(source);
    if (!canControl()) {
      return;
    }
    const active = all.filter((each) => each.enabled);
    const reply = await request("setBreakpoints", {
      source,
      breakpoints: active.map((each) => ({
        line: each.line,
        ...(each.condition ? { condition: each.condition } : {}),
        ...(each.hitCondition ? { hitCondition: each.hitCondition } : {}),
      })),
    });
    const answered = answers(reply);
    // Answers come in the order sent; disabled ones were not sent and stay unbound.
    const resultFor = (each: LineBreakpoint) =>
      answered[active.findIndex((sent) => sent.line === each.line)];
    setLines((now) =>
      new Map(now).set(
        key,
        (now.get(key) ?? []).map((each) => bind(each, resultFor(each))),
      ),
    );
    await publish();
  };

  const changeLines = (
    source: Source,
    change: (now: readonly LineBreakpoint[]) => LineBreakpoint[],
  ) => {
    const key = sourceKey(source);
    const next = change(lines().get(key) ?? []);
    setSources((now) => (now.has(key) ? now : new Map(now).set(key, source)));
    setLines((now) => new Map(now).set(key, next));
    sendLines(source, next).catch((error: unknown) =>
      toast({ message: error instanceof Error ? error.message : String(error), tone: "err" }),
    );
  };

  const toggleLine = (source: Source, line: number) =>
    changeLines(source, (now) =>
      now.some((each) => each.line === line)
        ? now.filter((each) => each.line !== line)
        : [...now, freshLine(line)].toSorted(byLine),
    );

  const editLine = (source: Source, line: number, change: Partial<LineBreakpoint>) =>
    changeLines(source, (now) =>
      now.some((each) => each.line === line)
        ? now.map((each) => (each.line === line ? { ...each, ...change } : each))
        : [...now, { ...freshLine(line), ...change }].toSorted(byLine),
    );

  const sendFunctions = async (all: readonly FunctionBreakpoint[]) => {
    const active = all.filter((each) => each.enabled);
    const reply = await request("setFunctionBreakpoints", {
      breakpoints: active.map((each) => ({
        name: each.name,
        ...(each.condition ? { condition: each.condition } : {}),
      })),
    });
    const answered = answers(reply);
    const resultFor = (each: FunctionBreakpoint) =>
      answered[active.findIndex((sent) => sent.name === each.name)];
    setFunctions((now) => now.map((each) => bind(each, resultFor(each))));
    await publish();
  };

  const changeFunctions = (
    change: (now: readonly FunctionBreakpoint[]) => FunctionBreakpoint[],
  ) => {
    const next = change(functions());
    setFunctions(next);
    sendFunctions(next).catch((error: unknown) =>
      toast({ message: error instanceof Error ? error.message : String(error), tone: "err" }),
    );
  };

  const sendWatchpoints = async (all: readonly Watchpoint[]) => {
    const reply = await request("setDataBreakpoints", {
      breakpoints: all.map((each) => ({ dataId: each.dataId, accessType: each.accessType })),
    });
    const answered = answers(reply);
    setWatchpoints((now) => now.map((each, at) => bind(each, answered[at])));
    await publish();
  };

  const sendInstructions = async (all: readonly InstructionBreakpoint[]) => {
    const reply = await request("setInstructionBreakpoints", {
      breakpoints: all.map((each) => ({ instructionReference: each.address })),
    });
    const answered = answers(reply);
    setInstructions((now) => now.map((each, at) => bind(each, answered[at])));
    await publish();
  };

  const toggleInstruction = (address: string) => {
    const now = instructions();
    const next = now.some((each) => each.address === address)
      ? now.filter((each) => each.address !== address)
      : [...now, { address, id: null, verified: false, message: "" }];
    setInstructions(next);
    sendInstructions(next).catch((error: unknown) =>
      toast({ message: error instanceof Error ? error.message : String(error), tone: "err" }),
    );
  };

  /** Asks the debugger whether an expression can be watched, then watches it. */
  const watch = async (expression: string, accessType: Watchpoint["accessType"] = "write") => {
    const current = frame();
    const info = await request("dataBreakpointInfo", {
      name: expression,
      ...(current ? { frameId: current.id } : {}),
    });
    const body = isRecord(info.body) ? info.body : {};
    if (typeof body.dataId !== "string") {
      throw new DebuggerError("watch", str(body.description, `${expression} cannot be watched`));
    }
    const dataId = body.dataId;
    const now = watchpoints();
    const next = now.some((each) => each.dataId === dataId)
      ? [...now]
      : [...now, { dataId, label: expression, accessType, id: null, verified: false, message: "" }];
    setWatchpoints(next);
    await sendWatchpoints(next);
  };

  const unwatch = (dataId: string) => {
    const next = watchpoints().filter((each) => each.dataId !== dataId);
    setWatchpoints(next);
    sendWatchpoints(next).catch(() => {});
  };

  /** A `breakpoint` event: one bound later, such as when a library it lives in loads. */
  function updateBreakpoint(changed: Record<string, unknown>) {
    if (typeof changed.id !== "number") {
      return;
    }
    const found = [...lines()].find(([, list]) => list.some((each) => each.id === changed.id));
    if (!found) {
      return;
    }
    const [key, list] = found;
    const update = (each: LineBreakpoint): LineBreakpoint =>
      each.id === changed.id
        ? bind(each, { ...changed, message: changed.message ?? each.message })
        : each;
    setLines((now) =>
      new Map(now).set(
        key,
        list.map((each) => update(each)),
      ),
    );
  }

  const thread = () => threadId();

  const run = {
    continue: () => {
      const id = thread();
      act("continue", id === null ? {} : { threadId: id });
    },
    pause: () => {
      const id = thread() ?? threads()[0]?.id;
      act("pause", id === undefined ? {} : { threadId: id });
    },
    step: (kind: "next" | "stepIn" | "stepOut") => {
      const id = thread();
      if (id !== null) {
        act(kind, { threadId: id, granularity: granularity() });
      }
    },
    restart: () => act("restart", {}),
    stop: () => act("disconnect", { terminateDebuggee: true }),
    start: () => act("configurationDone", {}),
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
    pushOutput,
    lines,
    sources,
    toggleLine,
    editLine,
    removeLines: (key: string) => {
      const source = sources().get(key);
      if (source) {
        changeLines(source, () => []);
      }
    },
    functions,
    addFunction: (name: string, condition = "") =>
      changeFunctions((now) =>
        now.some((each) => each.name === name)
          ? [...now]
          : [...now, { name, enabled: true, condition, id: null, verified: false, message: "" }],
      ),
    editFunction: (name: string, change: Partial<FunctionBreakpoint>) =>
      changeFunctions((now) =>
        now.map((each) => (each.name === name ? { ...each, ...change } : each)),
      ),
    removeFunction: (name: string) =>
      changeFunctions((now) => now.filter((each) => each.name !== name)),
    instructions,
    toggleInstruction,
    filters,
    exceptionChoices,
    editException,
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
    watchpoints,
    watch,
    unwatch,
    hits,
    granularity,
    setGranularity,
    run,
  };
}
