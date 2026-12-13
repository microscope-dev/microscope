import type { Source } from "../Board";
import type { Dashboard, Panel } from "../model";

export function freshId(board: Dashboard) {
  const ids = new Set(board.panels.map((panel) => panel.id));
  let n = 1;
  while (ids.has(`panel-${n}`)) n++;
  return `panel-${n}`;
}

export function arrange(
  board: Dashboard,
  panel: Panel,
  action: "up" | "down" | "duplicate" | "remove",
): Dashboard {
  const panels = board.panels.slice();
  const index = panels.indexOf(panel);
  if (index < 0) return board;
  if (action === "duplicate")
    panels.splice(index + 1, 0, { ...panel, id: freshId(board), title: `${panel.title} (copy)` });
  else {
    panels.splice(index, 1);
    if (action !== "remove")
      panels.splice(Math.max(0, index + (action === "up" ? -1 : 1)), 0, panel);
  }
  return { ...board, panels };
}

const quote = (value: string) => `'${value.replaceAll("'", "'\\''")}'`;

export function command(sql: string, source: Source, run?: string) {
  const { org, project, service, environment, fromNs, toNs, seconds } = source.scope;
  const args = ["microscope sql"];
  if (source.kind === "run") {
    // With no --run the CLI reads the latest run.
    if (run) args.push(`--run=${quote(run)}`);
  } else {
    if (org) args.push(`--org ${org}`);
    if (project !== undefined) args.push(`--project ${project}`);
    // --org and --project imply the server; without them only --remote selects it.
    if (!org && project === undefined) args.push("--remote");
  }
  if (service) args.push(`--service=${quote(service)}`);
  if (environment) args.push(`--environment=${quote(environment)}`);
  if (seconds && !fromNs && !toNs) args.push(`--since ${seconds}s`);
  if (fromNs) args.push(`--from ${quote(fromNs)}`);
  if (toNs) args.push(`--to ${quote(toNs)}`);
  return [...args, "--", quote(sql)].join(" ");
}
