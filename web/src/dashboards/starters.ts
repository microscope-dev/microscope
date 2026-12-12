import capture from "./capture.json";
import checkout from "./checkout.json";
import type { Dashboard } from "./model";
import comparison from "./profile-comparison.json";
import request from "./request.json";
import health from "./service-health.json";

export const starters = new Map<string, Dashboard>([
  ["checkout", checkout as Dashboard],
  ["service-health", health as Dashboard],
  ["request", request as Dashboard],
  ["profile-comparison", comparison as Dashboard],
  ["blank", { version: 1, title: "Untitled dashboard", panels: [] }],
  ["live", capture as Dashboard],
]);
