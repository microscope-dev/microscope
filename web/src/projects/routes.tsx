import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

import { HomePage } from "../home/product";
import { Redirect } from "../pages/Placeholder";
import { ProjectDetail } from "./ProjectDetail";

const ProjectOverview = lazy(() => import("./ProjectOverview"), { export: "ProjectOverview" });
const ProjectCollection = lazy(() => import("./ProjectCollection"), {
  export: "ProjectCollection",
});
const ProjectSymbols = lazy(() => import("./ProjectSymbols"), { export: "ProjectSymbols" });
const ProjectSettings = lazy(() => import("./ProjectSettings"), { export: "ProjectSettings" });

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: HomePage },
  { path: "/personal/settings", component: () => <Redirect to="/app/account/workspace" /> },
  {
    path: "/:id",
    component: ProjectDetail,
    children: [
      { path: "/", component: ProjectOverview },
      { path: "/collection", component: ProjectCollection },
      { path: "/symbols", component: ProjectSymbols },
      { path: "/settings", component: ProjectSettings },
    ],
  },
];
