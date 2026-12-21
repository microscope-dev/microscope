import type { Cell } from "../model";

export const httpCode =
  "coalesce(attrs['http.response.status_code'], attrs['http.status_code']) AS http_code";

export function outcome(status: Cell | undefined, code: Cell | undefined) {
  const http = Number(code);
  if (status === "error" || (http >= 500 && http < 600)) return "error";
  if (http >= 400 && http < 500) return "other";
  return status === "ok" || (http >= 200 && http < 400) ? "success" : "other";
}

export function duration(ns: number | bigint) {
  const n = Number(ns);
  if (!n) return "0 ms";
  const scale = Math.abs(n) >= 1e9 ? 1e9 : Math.abs(n) >= 1e6 ? 1e6 : Math.abs(n) >= 1e3 ? 1e3 : 1;
  const unit = scale === 1e9 ? "s" : scale === 1e6 ? "ms" : scale === 1e3 ? "µs" : "ns";
  return `${Number((n / scale).toPrecision(3))} ${unit}`;
}
