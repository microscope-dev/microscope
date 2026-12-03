import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

const Overview = lazy(() => import("./Overview"), { export: "Overview" });
const Tokens = lazy(() => import("./Tokens"), { export: "Tokens" });
const Preferences = lazy(() => import("./Preferences"), { export: "Preferences" });
const Security = lazy(() => import("./Security"), { export: "Security" });
const AccountDataPage = lazy(() => import("../data/DataPage"), { export: "AccountDataPage" });

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: Overview },
  { path: "/security", component: Security },
  { path: "/tokens", component: Tokens },
  { path: "/data/:tab", component: AccountDataPage },
  { path: "/preferences", component: Preferences },
];
