import { createEffect, createSignal, flush, untrack } from "solid-js";

import { isRecord } from "../api";
import { toast } from "../ui/Toast";
import { type Connection, isCoreDump } from "./connection";
import type { SessionStatus } from "./protocol";
import { DebuggerError, type Reply, type RequestOptions } from "./transport";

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
  const [capabilities, setCapabilities] = createSignal<unknown>(null);
  // Every ask moves the Memory pane, even to the address it already shows.
  const [memoryAt, setMemoryAt] = createSignal("", { equals: false });
  let stopSeq = 0;
  let outputSeq = 0;
  // The latest stack and thread asks; an answer to an older one is stale and dropped.
  let framesAsked = 0;
  let threadsAsked = 0;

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

  const frame = (): Frame | null => frames()[frameIndex()] ?? null;

  /** Loads a thread's stack, unless another load starts first. Null when this one is stale. */
  const loadFrames = async (thread: number): Promise<Frame[] | null> => {
    framesAsked += 1;
    const mine = framesAsked;
    let list: Frame[] = [];
    try {
      list = parseFrames((await request("stackTrace", { threadId: thread, levels: 200 })).body);
    } catch {
      // An empty stack says it could not be read.
    }
    if (mine !== framesAsked) {
      return null;
    }
    setFrames(list);
    return list;
  };

  const selectThread = (thread: number, index = 0) => {
    setThreadId(thread);
    setFrameIndex(index);
    setFrames([]);
    loadFrames(thread).catch(() => {});
  };

  const refreshThreads = async () => {
    threadsAsked += 1;
    const mine = threadsAsked;
    const list = parseThreads((await request("threads")).body);
    if (mine === threadsAsked) {
      setThreads(list);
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
    setThreadId(thread);
    setFrameIndex(0);
    setEpoch((now) => now + 1);
    const [, list] = await Promise.all([
      refreshThreads().catch(() => {}),
      thread === null ? null : loadFrames(thread),
    ]);
    const top = list?.[0];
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
    setThreadId(null);
    setFrameIndex(0);
  };

  /** The program is gone, or another took its place. */
  const clearProgramState = () => {
    forgetStop();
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
            updateBreakpoint(body.breakpoint);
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
    let greeted = false;
    const catchUp = (state: ReturnType<typeof transport.state>) => {
      if (state.kind !== "open") {
        return;
      }
      setCore(isCoreDump(state.hello.process));
      setCapabilities(state.hello.capabilities);
      adopt(parseShared(state.hello.breakpoints));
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

  const filters = (): ExceptionFilter[] => parseFilters(capabilities());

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

  // Each kind's latest send. The debugger answers in order, so an older answer is for a list
  // that a newer send has replaced; binding it would show, and publish, the wrong ids.
  const sends = new Map<string, number>();
  const ticket = (kind: string) => {
    const mine = (sends.get(kind) ?? 0) + 1;
    sends.set(kind, mine);
    return () => sends.get(kind) === mine;
  };

  const sendExceptions = async (all: readonly ExceptionChoice[]) => {
    const current = ticket("exceptions");
    const active = all.filter((each) => each.enabled);
    const reply = await request("setExceptionBreakpoints", {
      filters: [],
      filterOptions: active.map((each) => ({
        filterId: each.filter,
        ...(each.condition ? { condition: each.condition } : {}),
      })),
    });
    if (!current()) {
      return;
    }
    const answered = answers(reply);
    // Bound by filter into the list as it is now, which may have changed meanwhile.
    setExceptions((now) =>
      (now ?? all).map((each): ExceptionChoice => {
        const result = answered[active.findIndex((sent) => sent.filter === each.filter)];
        const ok = isRecord(result);
        return {
          filter: each.filter,
          enabled: each.enabled,
          condition: each.condition,
          verified: ok ? result.verified !== false : true,
          message: ok ? str(result.message) : "",
        };
      }),
    );
    await publish();
  };

  const editException = (filter: string, change: Partial<ExceptionChoice>) => {
    if (!canControl()) {
      return;
    }
    const next = [...exceptionChoices()];
    const at = next.findIndex((each) => each.filter === filter);
    const found = next[at];
    if (found) {
      next[at] = { ...found, ...change };
    }
    setExceptions(next);
    sendExceptions(next).catch(failed);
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
  // it sends rather than reading back a signal it just set. Answers come in the order sent, and
  // each binds to the breakpoint it was sent for; disabled ones were not sent and stay unbound.
  const sendLines = async (source: Source, all: readonly LineBreakpoint[]) => {
    const key = sourceKey(source);
    const current = ticket(`lines:${key}`);
    const active = all.filter((each) => each.enabled);
    const reply = await request("setBreakpoints", {
      source,
      breakpoints: active.map((each) => ({
        line: each.line,
        ...(each.condition ? { condition: each.condition } : {}),
        ...(each.hitCondition ? { hitCondition: each.hitCondition } : {}),
      })),
    });
    if (!current()) {
      return;
    }
    const answered = answers(reply);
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
    if (!canControl()) {
      return;
    }
    const key = sourceKey(source);
    const next = change(lines().get(key) ?? []);
    setSources((now) => (now.has(key) ? now : new Map(now).set(key, source)));
    setLines((now) => new Map(now).set(key, next));
    sendLines(source, next).catch(failed);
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
    const current = ticket("functions");
    const active = all.filter((each) => each.enabled);
    const reply = await request("setFunctionBreakpoints", {
      breakpoints: active.map((each) => ({
        name: each.name,
        ...(each.condition ? { condition: each.condition } : {}),
      })),
    });
    if (!current()) {
      return;
    }
    const answered = answers(reply);
    const resultFor = (each: FunctionBreakpoint) =>
      answered[active.findIndex((sent) => sent.name === each.name)];
    setFunctions((now) => now.map((each) => bind(each, resultFor(each))));
    await publish();
  };

  const changeFunctions = (
    change: (now: readonly FunctionBreakpoint[]) => FunctionBreakpoint[],
  ) => {
    if (!canControl()) {
      return;
    }
    const next = change(functions());
    setFunctions(next);
    sendFunctions(next).catch(failed);
  };

  const sendWatchpoints = async (all: readonly Watchpoint[]) => {
    const current = ticket("watchpoints");
    const reply = await request("setDataBreakpoints", {
      breakpoints: all.map((each) => ({ dataId: each.dataId, accessType: each.accessType })),
    });
    if (!current()) {
      return;
    }
    const answered = answers(reply);
    setWatchpoints((now) =>
      now.map((each) => bind(each, answered[all.findIndex((sent) => sent.dataId === each.dataId)])),
    );
    await publish();
  };

  const sendInstructions = async (all: readonly InstructionBreakpoint[]) => {
    const current = ticket("instructions");
    const reply = await request("setInstructionBreakpoints", {
      breakpoints: all.map((each) => ({ instructionReference: each.address })),
    });
    if (!current()) {
      return;
    }
    const answered = answers(reply);
    setInstructions((now) =>
      now.map((each) =>
        bind(each, answered[all.findIndex((sent) => sent.address === each.address)]),
      ),
    );
    await publish();
  };

  const toggleInstruction = (address: string) => {
    if (!canControl()) {
      return;
    }
    const now = instructions();
    const next = now.some((each) => each.address === address)
      ? now.filter((each) => each.address !== address)
      : [...now, { address, id: null, verified: false, message: "" }];
    setInstructions(next);
    sendInstructions(next).catch(failed);
  };

  /** Asks the debugger whether an expression can be watched, then watches it. */
  const watch = async (expression: string, accessType: Watchpoint["accessType"] = "write") => {
    if (!canControl()) {
      throw new DebuggerError("refused", "Only the person in control can set watchpoints");
    }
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
    if (!canControl()) {
      return;
    }
    const next = watchpoints().filter((each) => each.dataId !== dataId);
    setWatchpoints(next);
    sendWatchpoints(next).catch(failed);
  };

  /** A `breakpoint` event: one bound later, such as when a library it lives in loads. */
  function updateBreakpoint(changed: Record<string, unknown>) {
    if (typeof changed.id !== "number") {
      return;
    }
    const update = <T extends Bound>(each: T): T =>
      each.id === changed.id
        ? bind(each, { ...changed, message: changed.message ?? each.message })
        : each;
    const has = (list: readonly Bound[]) => list.some((each) => each.id === changed.id);
    if ([...lines().values()].some((list) => has(list))) {
      setLines(
        (now) => new Map([...now].map(([key, list]) => [key, list.map((each) => update(each))])),
      );
    }
    if (has(functions())) {
      setFunctions((now) => now.map((each) => update(each)));
    }
    if (has(instructions())) {
      setInstructions((now) => now.map((each) => update(each)));
    }
    if (has(watchpoints())) {
      setWatchpoints((now) => now.map((each) => update(each)));
    }
  }

  // What each run control may do now. A core dump cannot run, so only Stop, which closes it,
  // works on one; a viewer can do none of it.
  const live = () => canControl() && !core();
  const can = {
    start: () => live() && status() === "loaded",
    continue: () => live() && status() === "stopped",
    pause: () => live() && status() === "running",
    step: () => live() && status() === "stopped" && threadId() !== null,
    // A remote program is not ours to restart or end; Detach lets go of it instead.
    restart: () => live() && !connection.remote && status() !== "idle",
    stop: () => canControl() && !connection.remote && status() !== "idle",
  };

  /** Sends a run request if it is allowed now, and says whether it did. */
  const runIf = (allowed: () => boolean, command: string, args: () => unknown) => () => {
    if (!allowed()) {
      return false;
    }
    act(command, args());
    return true;
  };

  const run = {
    continue: runIf(can.continue, "continue", () => {
      const id = threadId();
      return id === null ? {} : { threadId: id };
    }),
    pause: runIf(can.pause, "pause", () => {
      const id = threadId() ?? threads()[0]?.id;
      return id === undefined ? {} : { threadId: id };
    }),
    step: (kind: "next" | "stepIn" | "stepOut") =>
      runIf(can.step, kind, () => ({ threadId: threadId(), granularity: granularity() }))(),
    restart: runIf(can.restart, "restart", () => ({})),
    // The debugger decides: it ends a program it launched and lets go of one it attached to.
    stop: runIf(can.stop, "disconnect", () => ({})),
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
    lines,
    sources,
    toggleLine,
    editLine,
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
    can,
    run,
  };
}
