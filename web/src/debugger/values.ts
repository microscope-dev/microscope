import { isRecord } from "../api";

/** One DAP variable, or the answer to an evaluate, as the value panes show it. */
export interface Value {
  name: string;
  value: string;
  type: string;
  /** Opens its children; 0 when it has none. */
  ref: number;
  named: number | null;
  indexed: number | null;
  /** An expression that reads it again, when the debugger knows one. */
  path: string | null;
  memory: string | null;
  readOnly: boolean;
}

const count = (value: unknown) => (typeof value === "number" && value >= 0 ? value : null);

export function parseValue(each: Record<string, unknown>, name?: string): Value {
  const hint = isRecord(each.presentationHint) ? each.presentationHint : {};
  const attributes = Array.isArray(hint.attributes) ? hint.attributes : [];
  const shown = typeof each.value === "string" ? each.value : each.result;
  return {
    name: name ?? (typeof each.name === "string" ? each.name : "?"),
    value: typeof shown === "string" ? shown : "",
    type: typeof each.type === "string" ? each.type : "",
    ref: typeof each.variablesReference === "number" ? each.variablesReference : 0,
    named: count(each.namedVariables),
    indexed: count(each.indexedVariables),
    path: typeof each.evaluateName === "string" ? each.evaluateName : null,
    memory: typeof each.memoryReference === "string" ? each.memoryReference : null,
    readOnly: attributes.includes("readOnly"),
  };
}

export function parseValues(body: unknown): Value[] {
  const list = isRecord(body) && Array.isArray(body.variables) ? body.variables : [];
  return list.filter((each) => isRecord(each)).map((each) => parseValue(each));
}

export interface Scope {
  name: string;
  ref: number;
  expensive: boolean;
  registers: boolean;
}

export function parseScopes(body: unknown): Scope[] {
  const list = isRecord(body) && Array.isArray(body.scopes) ? body.scopes : [];
  return list
    .filter((each) => isRecord(each))
    .map((each) => ({
      name: typeof each.name === "string" ? each.name : "?",
      ref: typeof each.variablesReference === "number" ? each.variablesReference : 0,
      expensive: each.expensive === true,
      registers: each.presentationHint === "registers",
    }));
}

/** How many points the Plot column keeps per value. */
export const HISTORY = 32;
/** How many values keep a plot at once. */
export const MOST_PLOTS = 2_000;

/** Reads a shown value as a number for the Plot column: decimal, hex, or float. */
export function plotNumber(text: string): number | null {
  const trimmed = text.trim();
  if (/^-?0x[0-9a-f]+$/iu.test(trimmed)) {
    const negative = trimmed.startsWith("-");
    const magnitude = Number(BigInt(trimmed.replace("-", "")));
    return negative ? -magnitude : magnitude;
  }
  if (/^-?(\d+\.?\d*|\.\d+)(e[-+]?\d+)?$/iu.test(trimmed)) {
    // 1e400 reads as Infinity, which has no place on a plot.
    const number = Number(trimmed);
    return Number.isFinite(number) ? number : null;
  }
  return null;
}

/**
 * What each value showed at earlier stops, keyed by a row's place in a tree. A row whose text
 * differs from the stop before is marked changed, and numbers keep a short history to plot.
 */
export function createRecall() {
  let stop = -1;
  let now = new Map<string, string>();
  let before = new Map<string, string>();
  const history = new Map<string, number[]>();

  return {
    /** Records a row at a stop and says what it was at the stop before, if it was seen then. */
    note(at: number, key: string, text: string): string | undefined {
      if (at > stop) {
        before = stop === -1 ? new Map() : now;
        now = new Map();
        stop = at;
      }
      if (at < stop) {
        return undefined;
      }
      if (!now.has(key)) {
        now.set(key, text);
        const number = plotNumber(text);
        if (number === null) {
          history.delete(key);
        } else {
          const points = history.get(key) ?? [];
          points.push(number);
          // Last used goes last, so the first is the one to forget when there are too many,
          // such as old console results and locals long out of scope.
          history.delete(key);
          history.set(key, points.slice(-HISTORY));
          const oldest = history.keys().next();
          if (history.size > MOST_PLOTS && !oldest.done) {
            history.delete(oldest.value);
          }
        }
      }
      return before.get(key);
    },
    points: (key: string): readonly number[] => history.get(key) ?? [],
  };
}

export type Recall = ReturnType<typeof createRecall>;
