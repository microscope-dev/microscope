import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

const Library = lazy(() => import("./Pages"), { export: "Library" });
const ExamplePage = lazy(() => import("./Pages"), { export: "ExamplePage" });

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: Library },
  { path: "/:id", component: ExamplePage },
];
