import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

import { ProjectDetail, ProjectsLanding } from "./ProjectDetail";
import { ProjectsShell } from "./ProjectsShell";

const PersonalSettings = lazy(() => import("./PersonalSettings"), { export: "PersonalSettings" });
const ProjectOverview = lazy(() => import("./ProjectOverview"), { export: "ProjectOverview" });
const ProjectCollection = lazy(() => import("./ProjectCollection"), {
  export: "ProjectCollection",
});
const ProjectSymbols = lazy(() => import("./ProjectSymbols"), { export: "ProjectSymbols" });
const ProjectSettings = lazy(() => import("./ProjectSettings"), { export: "ProjectSettings" });

export const routes: readonly RouteDefinition[] = [
  {
    path: "/",
    component: ProjectsShell,
    children: [
      { path: "/", component: ProjectsLanding },
      { path: "/personal/settings", component: PersonalSettings },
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
    ],
  },
];
