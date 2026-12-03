import { type RouteDefinition, useParams } from "@solidjs/router";
import { lazy, Show } from "solid-js";

const ProfilerHub = lazy(() => import("../pages/ProfilerHub"), { export: "ProfilerHub" });
const LocalProfiler = lazy(() => import("./Workspace"), { export: "LocalProfiler" });
const CloudCapture = lazy(() => import("./Workspace"), { export: "CloudCapture" });
const DashboardPage = lazy(() => import("../fleet/SavedPages"), { export: "DashboardPage" });
const SessionPage = lazy(() => import("../fleet/SavedPages"), { export: "SessionPage" });
const LivePage = lazy(() => import("../fleet/SavedPages"), { export: "LivePage" });

function CloudCapturePage() {
  const params = useParams<{ id: string }>();
  // Keyed, so following a link to another capture opens it rather than keeping this one.
  return (
    <Show when={params.id} keyed>
      {(id) => <CloudCapture id={id} />}
    </Show>
  );
}

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: ProfilerHub },
  { path: "/dashboards/:id", component: DashboardPage },
  { path: "/sessions/:id", component: SessionPage },
  { path: "/captures/:id", component: CloudCapturePage },
  { path: "/local", component: LocalProfiler },
  { path: "/live", component: LivePage },
];
