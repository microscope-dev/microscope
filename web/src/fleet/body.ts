/** Structured clone preserves bigint. Emit integer tokens for services' i64 timestamps. */
export function fleetBody(body: unknown): string {
  const { rawJSON } = JSON as JSON & { rawJSON?: (value: string) => unknown };
  return JSON.stringify(body, (_, value: unknown) => {
    if (typeof value !== "bigint") return value;
    if (!rawJSON) throw new Error("This browser cannot send exact nanosecond timestamps.");
    return rawJSON(String(value));
  });
}
