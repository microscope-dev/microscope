import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

import { AccountFrame } from "./Frame";

const General = lazy(() => import("./Overview"), { export: "Overview" });
const Security = lazy(() => import("./Security"), { export: "Security" });
const Sessions = lazy(() => import("./Sessions"), { export: "Sessions" });
const AccountDataPage = lazy(() => import("../data/DataPage"), { export: "AccountDataPage" });

export const routes: readonly RouteDefinition[] = [
  {
    path: "/",
    component: AccountFrame,
    children: [
      { path: "/", component: General },
      { path: "/security", component: Security },
      { path: "/sessions", component: Sessions },
      { path: "/data/:tab", component: AccountDataPage },
    ],
  },
];
