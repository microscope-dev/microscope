import { formatDurationNs } from "../../time/format";
import type { Cell } from "../model";

export const httpCode =
  "coalesce(attrs['http.response.status_code'], attrs['http.status_code']) AS http_code";

export function outcome(status: Cell | undefined, code: Cell | undefined) {
  const http = Number(code);
  if (status === "error" || (http >= 500 && http < 600)) return "error";
  if (http >= 400 && http < 500) return "other";
  return status === "ok" || (http >= 200 && http < 400) ? "success" : "other";
}

export const duration = formatDurationNs;
