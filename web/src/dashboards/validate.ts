import { isRecord } from "../api";
import { type Engine, loadEngine } from "../profiler/engine/engine";
import type { Dashboard } from "./model";

let validator: Promise<Engine> | undefined;

function engine() {
  validator ??= loadEngine().catch((error: unknown) => {
    validator = undefined;
    throw error;
  });
  return validator;
}

export async function sqlCatalog(): Promise<unknown> {
  const { json } = (await engine()).query(0, "sqlCatalog", {});
  return JSON.parse(new TextDecoder().decode(json));
}

export interface Catalog {
  tables: { name: string; columns: { name: string; type: string; description: string }[] }[];
  functions: { name: string; signature: string }[];
  examples: { title: string; sql: string }[];
}

export function readCatalog(value: unknown): Catalog {
  if (!isRecord(value) || !Array.isArray(value.tables) || !Array.isArray(value.examples))
    throw new Error("Invalid schema");
  return {
    tables: value.tables,
    examples: value.examples,
    functions: Array.isArray(value.functions) ? value.functions : [],
  };
}

export async function parseDashboard(input: string | Dashboard): Promise<Dashboard> {
  (await engine()).validateDashboard(typeof input === "string" ? input : JSON.stringify(input));
  return typeof input === "string" ? (JSON.parse(input) as Dashboard) : input;
}
