import { defineRoutes, useNavigate, useParams } from "@solidjs/router";
import { onSettled } from "solid-js";

import { NotFound, Placeholder } from "./pages/Placeholder";
import { ProfilerHub } from "./pages/ProfilerHub";
import { WorkspaceFrame } from "./pages/Workspace";
import { useRuntime } from "./runtime";

function Redirect(props: { to: string }) {
  const navigate = useNavigate();
  onSettled(() => navigate(props.to, { replace: true }));
  return null;
}

function Home() {
  const runtime = useRuntime();
  return runtime.mode === "local" ? (
    <Redirect to="/app/debug/start" />
  ) : (
    <Placeholder title="Home" epic={9} />
  );
}

const page = (title: string, epic: number) => () => <Placeholder title={title} epic={epic} />;

function DebugSession() {
  const params = useParams<{ session: string }>();
  return <WorkspaceFrame kind="debugger" title={`Debug session ${params.session}`} />;
}

function ProfilerWorkspace(props: { what: string }) {
  const params = useParams<{ id?: string }>();
  return (
    <WorkspaceFrame
      kind="profiler"
      title={params.id === undefined ? props.what : `${props.what} ${params.id}`}
    />
  );
}

/**
 * Every page under /app. Plain paths keep this the one list of URLs; areas.ts maps a path to its
 * product and layout. Cloud-only areas render here too, and the shell blocks them in local mode.
 */
export const routes = defineRoutes([
  { path: "/", component: () => <Redirect to="/app" /> },
  { path: "/app", component: Home },

  { path: "/app/login", component: page("Sign in", 6) },
  { path: "/app/signup", component: page("Create an account", 6) },
  { path: "/app/confirm-email", component: page("Confirm your email", 6) },
  { path: "/app/login-link", component: page("Signing you in", 6) },
  { path: "/app/reset-password", component: page("Reset your password", 6) },
  { path: "/app/signed-in", component: page("Signing you in", 6) },
  { path: "/app/sso", component: page("Single sign-on", 6) },
  { path: "/app/cli-login", component: page("Approve CLI login", 6) },
  { path: "/app/join", component: page("Join a session", 6) },

  { path: "/app/debug", component: () => <Redirect to="/app/debug/start" /> },
  { path: "/app/debug/start", component: page("Start debugging", 3) },
  { path: "/app/debug/s/:session", component: DebugSession },

  { path: "/app/profiler", component: ProfilerHub },
  {
    path: "/app/profiler/dashboards/:id",
    component: () => <ProfilerWorkspace what="Dashboard" />,
  },
  { path: "/app/profiler/sessions/:id", component: () => <ProfilerWorkspace what="Session" /> },
  { path: "/app/profiler/captures/:id", component: () => <ProfilerWorkspace what="Capture" /> },
  { path: "/app/profiler/local", component: () => <ProfilerWorkspace what="Local capture" /> },

  { path: "/app/machines", component: page("Machines", 8) },
  { path: "/app/machines/add", component: page("Add a machine", 8) },
  { path: "/app/machines/keys", component: page("Enrollment keys", 8) },
  { path: "/app/machines/:id", component: page("Machine", 8) },

  { path: "/app/orgs", component: page("Organizations", 7) },
  { path: "/app/orgs/:id/data/:tab", component: page("Data policy", 7) },
  { path: "/app/orgs/:id/:section?", component: page("Organization", 7) },

  { path: "/app/account", component: page("Account", 6) },
  { path: "/app/account/security", component: page("Security", 6) },
  { path: "/app/account/tokens", component: page("CLI tokens", 6) },
  { path: "/app/account/data/:tab", component: page("Your data", 7) },
  { path: "/app/account/preferences", component: page("Preferences", 6) },

  { path: "/app/metrics/*rest", component: page("Metrics", 11) },
  { path: "/app/logs/*rest", component: page("Logs", 11) },
  { path: "/app/traces/*rest", component: page("Traces", 11) },

  { path: "*rest", component: NotFound },
]);
