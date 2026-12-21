import capture from "./capture.json";
import type { Dashboard } from "./model";
import comparison from "./profile-comparison.json";
import { requestsSql } from "./requests/overview";
import health from "./service-health.json";

// Recorded runs keep their inline waterfall. Hosted requests open a shareable trace.
export const hostedHealth: Dashboard = {
  version: 1,
  title: health.title,
  panels: [
    {
      id: "requests",
      title: "Request explorer",
      width: 12,
      sql: requestsSql,
      view: { mark: "traces", explorer: true, panelHeight: 528 },
    },
    ...(health as Dashboard).panels
      .filter(({ id }) => id === "logs" || id === "failures" || id === "cost")
      .map((panel) => Object.assign({}, panel, { width: panel.profile ? 12 : 6 })),
  ],
};

export const starters = new Map<string, Dashboard>([
  ["service-health", health as Dashboard],
  ["profile-comparison", comparison as Dashboard],
  ["blank", { version: 1, title: "Untitled dashboard", panels: [] }],
  ["live", capture as Dashboard],
]);
