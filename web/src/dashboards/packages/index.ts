import type { RendererCode } from "../../visualize/sandbox";
import { markOf, type Result, type View } from "../model";
import draw from "./draw.js?raw";
import budget from "./latency-budget.js?raw";
import { project, roles, type Projection } from "./project";

export interface Package {
  id: string;
  api: 1;
  projection: Projection;
  /** Positive numeric settings, with their defaults. */
  options: Record<string, number>;
  source: string;
}

export const latencyBudget: Package = Object.freeze({
  id: "team/latency-budget@1",
  api: 1,
  projection: "latency",
  options: Object.freeze({ above: 200 }),
  source: budget,
});
export const exampleJson = JSON.stringify(latencyBudget);

const bundled = new Map<string, Package>();
for (const id of Object.keys(roles) as Projection[]) {
  bundled.set(id, {
    api: 1,
    id,
    projection: id,
    options: id === "latency" ? { above: 200 } : {},
    source: id === "latency" ? budget : draw,
  });
}
export const marks = [...bundled.keys()];
const approved = new Map<string, Package>();

export async function packageDigest(bytes: string): Promise<string> {
  const hash = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(bytes));
  const hex = Array.from(new Uint8Array(hash), (b) => b.toString(16).padStart(2, "0")).join("");
  return `sha256:${hex}`;
}

/** Worker timeouts don't bound allocation. Only the reviewed API 1 example can run. */
export async function approve(bytes: string, digest: string): Promise<void> {
  const actual = await packageDigest(bytes);
  if (actual !== digest.toLowerCase()) throw new Error("Package digest mismatch");
  if (bytes !== exampleJson)
    throw new Error("Only the vetted latency budget package (API 1) is supported");
  approved.set(actual, latencyBudget);
}

function positive(n: unknown): n is number {
  return typeof n === "number" && Number.isFinite(n) && n > 0;
}

export function prepare(view: View, result: Result, width: number, offset: number, height: number) {
  const id = markOf(view);
  const settings = typeof view === "string" ? { mark: view } : view;
  const digest = settings.digest?.toLowerCase();
  const pkg = digest === undefined ? bundled.get(id) : approved.get(digest);
  if (!pkg || pkg.id !== id) throw new Error(`${id}: package missing or digest not approved`);
  if (
    !positive(width) ||
    !positive(height) ||
    !Number.isFinite(offset) ||
    width > 32768 ||
    height > 32768
  ) {
    throw new Error(`${id}: invalid viewport`);
  }
  const options = { ...pkg.options };
  let focus: string | undefined;
  for (const [key, value] of Object.entries(settings)) {
    if (["fields", "digest", "mark"].includes(key)) continue;
    if (key === "focus" && (id === "flame" || id === "differential") && typeof value === "string") {
      focus = value;
      continue;
    }
    if (!Object.hasOwn(options, key)) throw new Error(`${id}: unknown option ${key}`);
    if (!positive(value)) throw new Error(`${id}: ${key} must be a positive number`);
    options[key] = value;
  }
  const code: RendererCode = {
    name: id,
    digest: digest ?? `bundled:${id}@${pkg.api}`,
    source: pkg.source,
  };
  const { indices, total, ...slice } = project(
    pkg.projection,
    settings.fields ?? {},
    result,
    width,
    Math.max(0, offset),
    height,
    focus,
  );
  const { fromNs, toNs, resolution, truncated } = result;
  const input = {
    ...slice,
    height,
    projection: pkg.projection,
    options,
    range: { fromNs, toNs, resolution, truncated },
  };
  if (JSON.stringify(input).length > 8 * 1024 * 1024) {
    throw new Error(
      `${id}: projected input exceeds 8 million characters; select fewer or shorter fields`,
    );
  }
  return { code, input, indices, height: total };
}
