import { type RouteDefinition, useParams } from "@solidjs/router";
import { lazy } from "solid-js";

import { Redirect } from "../pages/Placeholder";

const DebugWorkspace = lazy(() => import("./DebugWorkspace"), { export: "DebugWorkspace" });
const StartPage = lazy(() => import("./StartPage"), { export: "StartPage" });

function DebugSession() {
  const params = useParams<{ session: string }>();
  return <DebugWorkspace session={params.session} />;
}

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: () => <Redirect to="/app/debug/start" /> },
  { path: "/start", component: StartPage },
  { path: "/s/:session", component: DebugSession },
];
