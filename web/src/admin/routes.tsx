import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

const AdminPage = lazy(() => import("./AdminPage"), { export: "AdminPage" });

export const routes: readonly RouteDefinition[] = [{ path: "/", component: AdminPage }];
