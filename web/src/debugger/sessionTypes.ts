import { isRecord } from "../api";
import type { Reply } from "./transport";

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
  boundLine?: number | undefined;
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

/** A breakpoint created from the debug console (owned by DAP's `Group::Console`). */
export interface ConsoleBreakpoint {
  id: number;
  source: Source | null;
  line: number | null;
  address: string | null;
  verified: boolean;
  message: string;
}

export type Granularity = "line" | "instruction";

export interface Bound {
  id: number | null;
  verified: boolean;
  message: string;
}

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

/** The breakpoint list the hub keeps for the session, as a controller's page last published it. */
export interface SharedBreakpoints {
  lines: { source: Source; breakpoints: LineBreakpoint[] }[];
  functions: FunctionBreakpoint[];
  instructions: InstructionBreakpoint[];
  watchpoints: Watchpoint[];
  console?: ConsoleBreakpoint[];
  /** Null until someone changes a filter: the debugger's defaults apply. */
  exceptions: ExceptionChoice[] | null;
}

export const num = (value: unknown, fallback = 0) => (typeof value === "number" ? value : fallback);
export const str = (value: unknown, fallback = "") =>
  typeof value === "string" ? value : fallback;

/** What the debugger answered for one breakpoint, or unbound when it did not answer for it. */
export function bind<T extends Bound>(each: T, result: unknown): T {
  if (!isRecord(result)) {
    return { ...each, id: null, verified: false };
  }
  return {
    ...each,
    id: typeof result.id === "number" ? result.id : null,
    verified: result.verified === true,
    ...("line" in each
      ? { boundLine: result.verified && typeof result.line === "number" ? result.line : undefined }
      : {}),
    message: str(result.message),
  };
}

export const answers = (reply: Reply): unknown[] =>
  isRecord(reply.body) && Array.isArray(reply.body.breakpoints) ? reply.body.breakpoints : [];

export const freshLine = (line: number): LineBreakpoint => ({
  line,
  enabled: true,
  condition: "",
  hitCondition: "",
  id: null,
  verified: false,
  message: "",
});

export const byLine = (a: LineBreakpoint, b: LineBreakpoint) => a.line - b.line;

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

const records = (value: unknown): Record<string, unknown>[] =>
  Array.isArray(value) ? value.filter((each) => isRecord(each)) : [];

const idOf = (each: Record<string, unknown>) => (typeof each.id === "number" ? each.id : null);

function parseSource(value: unknown): Source | null {
  if (!isRecord(value)) {
    return null;
  }
  return {
    ...(typeof value.name === "string" ? { name: value.name } : {}),
    ...(typeof value.path === "string" ? { path: value.path } : {}),
  };
}

export function parseConsoleBreakpoint(value: unknown): ConsoleBreakpoint | null {
  if (!isRecord(value) || typeof value.id !== "number") {
    return null;
  }
  const source = parseSource(value.source);
  const line = typeof value.line === "number" && value.line > 0 ? value.line : null;
  const address =
    typeof value.instructionReference === "string" && value.instructionReference !== ""
      ? value.instructionReference
      : typeof value.address === "string" && value.address !== ""
        ? value.address
        : null;
  return {
    id: value.id,
    source: source && sourceKey(source) !== "" ? source : null,
    line,
    address,
    verified: value.verified === true,
    message: str(value.message),
  };
}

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
          boundLine:
            each.verified === true && typeof each.boundLine === "number" && each.boundLine > 0
              ? each.boundLine
              : undefined,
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
    console: records(value.console).flatMap((each) => {
      const parsed = parseConsoleBreakpoint(each);
      return parsed ? [parsed] : [];
    }),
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

/** First non-subtle frame, falling back to index 0 when all frames are subtle. */
export function defaultFrameIndex(frames: readonly Frame[]): number {
  return Math.max(
    frames.findIndex((each) => !each.subtle),
    0,
  );
}

/** Number of leading subtle runtime frames before the first non-subtle frame (0 if all are subtle). */
export function leadingSubtleCount(frames: readonly Frame[]): number {
  return Math.max(
    frames.findIndex((each) => !each.subtle),
    0,
  );
}

export function frameLocation(frame: Frame): string {
  const file = frame.source?.name ?? frame.source?.path?.split("/").at(-1);
  return file && frame.line > 0 ? `${file}:${frame.line}` : "";
}

/** Where a frame is, as people read it: `parse_json at batch.rs:142`. */
export function frameWhere(frame: Frame): string {
  const location = frameLocation(frame);
  return location ? `${frame.name} at ${location}` : frame.name;
}

export const sourceKey = (source: Source) => source.path ?? source.name ?? "";
