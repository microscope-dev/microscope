/**
 * Links from one product into another, such as from a metric spike to the Profiler at that
 * time. Products link through these rather than building another product's paths.
 */
import { SCOPE, type Scope } from "./fleet/scope";
import { encode } from "./url";

/** The live fleet profile, sliced by org, time range, dimension filters, and function. */
export const profilerAt = (scope: Partial<Pick<Scope, "org" | "range" | "filter" | "fn">> = {}) =>
  `/app/profiler/live${encode(SCOPE, scope)}`;

export const profilerSession = (id: number) => `/app/profiler/sessions/${id}`;

export const profilerCapture = (id: number) => `/app/profiler/captures/${id}`;

export const debugSession = (id: number | string) =>
  `/app/debug/s/${encodeURIComponent(String(id))}`;

export const machinePage = (id: number) => `/app/machines/${id}`;
