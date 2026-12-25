import { createSignal, flush } from "solid-js";

import { isRecord } from "../api";
import {
  answers,
  bind,
  type Bound,
  byLine,
  type ConsoleBreakpoint,
  type ExceptionChoice,
  type ExceptionFilter,
  type Frame,
  freshLine,
  type FunctionBreakpoint,
  type InstructionBreakpoint,
  type LineBreakpoint,
  parseConsoleBreakpoint,
  parseFilters,
  type SharedBreakpoints,
  type Source,
  sourceKey,
  str,
  type Watchpoint,
} from "./sessionTypes";
import { DebuggerError, type Reply, type RequestOptions } from "./transport";

export interface BreakpointsDeps {
  canControl: () => boolean;
  capabilities: () => unknown;
  frame: () => Frame | null;
  request: (command: string, args?: unknown, options?: RequestOptions) => Promise<Reply>;
  failed: (error: unknown) => void;
}

/**
 * Breakpoint, watchpoint, instruction-trap, and exception-filter store for one debug session.
 * The page owns the list; each change resends one source's or kind's set and publishes to the hub.
 */
export function createBreakpointsStore(deps: BreakpointsDeps) {
  const { canControl, capabilities, frame, request, failed } = deps;
  const [lines, setLines] = createSignal<ReadonlyMap<string, readonly LineBreakpoint[]>>(new Map());
  const [sources, setSources] = createSignal<ReadonlyMap<string, Source>>(new Map());
  const [functions, setFunctions] = createSignal<readonly FunctionBreakpoint[]>([]);
  const [watchpoints, setWatchpoints] = createSignal<readonly Watchpoint[]>([]);
  const [instructions, setInstructions] = createSignal<readonly InstructionBreakpoint[]>([]);
  const [consoleBreakpoints, setConsoleBreakpoints] = createSignal<readonly ConsoleBreakpoint[]>(
    [],
  );
  const [exceptions, setExceptions] = createSignal<readonly ExceptionChoice[] | null>(null);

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
      console: [...consoleBreakpoints()],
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
    setConsoleBreakpoints(shared.console ?? []);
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

  const removeConsoleBreakpoint = (id: number) => {
    if (!canControl()) {
      return;
    }
    request("microscope/removeBreakpoint", { id })
      .then(() => {
        setConsoleBreakpoints((now) => now.filter((each) => each.id !== id));
        return publish();
      })
      .catch(failed);
  };

  /**
   * Reconciles DAP `breakpoint` events (`new`, `changed`, `removed`). Console-created breakpoints
   * live in `consoleBreakpoints` (matching DAP's `Group::Console`) so whole-group `setBreakpoints`
   * and `setFunctionBreakpoints` replacements never touch or duplicate them.
   */
  function handleBreakpointEvent(reason: string, changed: Record<string, unknown>) {
    if (typeof changed.id !== "number") {
      return;
    }
    const id = changed.id;
    const has = (list: readonly Bound[]) => list.some((each) => each.id === id);
    const inLines = () => [...lines().values()].some((list) => has(list));

    if (reason === "removed") {
      let touched = false;
      if (consoleBreakpoints().some((each) => each.id === id)) {
        setConsoleBreakpoints((now) => now.filter((each) => each.id !== id));
        touched = true;
      }
      if (inLines()) {
        setLines((now) => {
          const next = new Map<string, readonly LineBreakpoint[]>();
          for (const [key, list] of now) {
            const kept = list.filter((each) => each.id !== id);
            if (kept.length > 0) {
              next.set(key, kept);
            }
          }
          return next;
        });
        touched = true;
      }
      if (has(functions())) {
        setFunctions((now) => now.filter((each) => each.id !== id));
        touched = true;
      }
      if (has(instructions())) {
        setInstructions((now) => now.filter((each) => each.id !== id));
        touched = true;
      }
      if (has(watchpoints())) {
        setWatchpoints((now) => now.filter((each) => each.id !== id));
        touched = true;
      }
      if (touched && canControl()) {
        publish().catch(() => {});
      }
      return;
    }

    const update = <T extends Bound>(each: T): T =>
      each.id === id ? bind(each, { ...changed, message: changed.message ?? each.message }) : each;
    let matchedWeb = false;
    if (inLines()) {
      setLines(
        (now) => new Map([...now].map(([key, list]) => [key, list.map((each) => update(each))])),
      );
      matchedWeb = true;
    }
    if (has(functions())) {
      setFunctions((now) => now.map((each) => update(each)));
      matchedWeb = true;
    }
    if (has(instructions())) {
      setInstructions((now) => now.map((each) => update(each)));
      matchedWeb = true;
    }
    if (has(watchpoints())) {
      setWatchpoints((now) => now.map((each) => update(each)));
      matchedWeb = true;
    }

    const parsed = parseConsoleBreakpoint(changed);
    if (!parsed) {
      return;
    }
    const existingConsole = consoleBreakpoints().some((each) => each.id === id);
    if (existingConsole) {
      setConsoleBreakpoints((now) =>
        now.map((each) =>
          each.id === id
            ? {
                id,
                source: parsed.source ?? each.source,
                line: parsed.line ?? each.line,
                address: parsed.address ?? each.address,
                verified: parsed.verified,
                message: typeof changed.message === "string" ? parsed.message : each.message,
              }
            : each,
        ),
      );
      if (canControl()) {
        publish().catch(() => {});
      }
    } else if (reason === "new" && !matchedWeb) {
      setConsoleBreakpoints((now) => [...now, parsed].toSorted((a, b) => a.id - b.id));
      if (canControl()) {
        publish().catch(() => {});
      }
    }
  }

  return {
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
    consoleBreakpoints,
    removeConsoleBreakpoint,
    filters,
    exceptionChoices,
    editException,
    watchpoints,
    watch,
    unwatch,
    adopt,
    handleBreakpointEvent,
  };
}
