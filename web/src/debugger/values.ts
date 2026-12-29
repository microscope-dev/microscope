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

/** Remembers each row's text for comparison with the previous stop. */
export function createRecall() {
  let stop = -1;
  let now = new Map<string, string>();
  let before = new Map<string, string>();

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
      }
      return before.get(key);
    },
  };
}

export type Recall = ReturnType<typeof createRecall>;
