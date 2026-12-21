import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

import { HomePage } from "../home/product";
import { useRuntime } from "../runtime";
import { boardId } from "./product";

const LocalLibrary = lazy(() => import("./LocalLibrary"), { export: "LocalLibrary" });
const LocalPage = lazy(() => import("./Page"), { export: "LocalPage" });
const DashboardPage = lazy(() => import("../fleet/SavedPages"), { export: "DashboardPage" });
const SessionPage = lazy(() => import("../fleet/SavedPages"), { export: "SessionPage" });
const LivePage = lazy(() => import("../fleet/SavedPages"), { export: "LivePage" });
const CloudCapturePage = lazy(() => import("../fleet/SavedPages"), { export: "CloudCapturePage" });

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: () => (useRuntime().mode === "local" ? <LocalLibrary /> : <HomePage />) },
  { path: "/sessions", component: HomePage },
  { path: "/captures", component: HomePage },
  { path: "/local", component: LocalPage },
  { path: "/live", component: LivePage },
  { path: "/sessions/:id", component: SessionPage },
  { path: "/captures/:id", component: CloudCapturePage },
  { path: "/:id", matchFilters: { id: boardId }, component: DashboardPage },
];
