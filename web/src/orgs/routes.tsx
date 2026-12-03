import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

const OrgsPage = lazy(() => import("./List"), { export: "OrgsPage" });
const OrgPage = lazy(() => import("./Org"), { export: "OrgPage" });
const OrgDataPage = lazy(() => import("../data/DataPage"), { export: "OrgDataPage" });

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: OrgsPage },
  { path: "/:id/data/:tab", component: OrgDataPage },
  { path: "/:id/:section?", component: OrgPage },
];
