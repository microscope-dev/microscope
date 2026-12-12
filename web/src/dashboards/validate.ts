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

export async function parseDashboard(json: string): Promise<Dashboard> {
  (await engine()).validateDashboard(json);
  return JSON.parse(json) as Dashboard;
}
