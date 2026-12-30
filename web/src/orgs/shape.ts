import { getJson, isRecord, sendJson } from "../api";

/**
 * Small runtime checks for services' answers. A type comes from its check, so the two cannot
 * drift apart, and a surprise from the server fails loudly instead of rendering garbage.
 */
export type Check<T> = (value: unknown) => value is T;

export const num: Check<number> = (value): value is number =>
  typeof value === "number" && Number.isFinite(value);
export const str: Check<string> = (value): value is string => typeof value === "string";
export const bool: Check<boolean> = (value): value is boolean => typeof value === "boolean";

export const nullable =
  <T>(check: Check<T>): Check<T | null> =>
  (value): value is T | null =>
    value === null || check(value);

export const optional =
  <T>(check: Check<T>): Check<T | undefined> =>
  (value): value is T | undefined =>
    value === undefined || check(value);

export const nullish =
  <T>(check: Check<T>): Check<T | null | undefined> =>
  (value): value is T | null | undefined =>
    value === null || value === undefined || check(value);

/** A field services leaves out when it is false. */
export const flag: Check<boolean | undefined> = optional(bool);

export const oneOf =
  <const T extends string>(...values: readonly T[]): Check<T> =>
  (value): value is T =>
    typeof value === "string" && (values as readonly string[]).includes(value);

export const list =
  <T>(check: Check<T>): Check<T[]> =>
  (value): value is T[] =>
    Array.isArray(value) && value.every((each) => check(each));

export const dict =
  <T>(check: Check<T>): Check<Record<string, T>> =>
  (value): value is Record<string, T> =>
    isRecord(value) && Object.values(value).every((each) => check(each));

type Shape = Record<string, Check<unknown>>;
export type Of<S extends Shape> = { [K in keyof S]: S[K] extends Check<infer T> ? T : never };

/** The type a check accepts. */
export type Checked<C> = C extends Check<infer T> ? T : never;

export const record =
  <S extends Shape>(shape: S): Check<Of<S>> =>
  (value): value is Of<S> =>
    isRecord(value) && Object.entries(shape).every(([key, check]) => check(value[key]));

export function expectShape<T>(check: Check<T>, body: unknown, what: string): T {
  if (!check(body)) {
    throw new Error(`${what} answered with an unexpected shape`);
  }
  return body;
}

export async function get<T>(path: string, check: Check<T>): Promise<T> {
  return expectShape(check, await getJson(path), `GET ${path}`);
}

export async function send<T>(
  method: "POST" | "PUT" | "PATCH",
  path: string,
  body: unknown,
  check: Check<T>,
): Promise<T> {
  return expectShape(check, await sendJson(method, path, body), `${method} ${path}`);
}
