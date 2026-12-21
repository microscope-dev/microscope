import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

import { AccountFrame } from "./Frame";

const General = lazy(() => import("./Overview"), { export: "Overview" });
const Security = lazy(() => import("./Security"), { export: "Security" });
const Workspace = lazy(() => import("./Workspace"), { export: "Workspace" });

export const routes: readonly RouteDefinition[] = [
  {
    path: "/",
    component: AccountFrame,
    children: [
      { path: "/", component: General },
      { path: "/security", component: Security },
      { path: "/workspace", component: Workspace },
    ],
  },
];
