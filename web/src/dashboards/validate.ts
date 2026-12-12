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

export async function parseDashboard(input: string | Dashboard): Promise<Dashboard> {
  (await engine()).validateDashboard(typeof input === "string" ? input : JSON.stringify(input));
  return typeof input === "string" ? (JSON.parse(input) as Dashboard) : input;
}
