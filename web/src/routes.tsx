import { defineRoutes, useNavigate, useParams } from "@solidjs/router";
import { lazy, onSettled, Show } from "solid-js";

import { NotFound, Placeholder } from "./pages/Placeholder";
import { useRuntime } from "./runtime";

// Each product area is its own chunk, so the shell's first load stays inside the JS budget.
const ProfilerHub = lazy(() => import("./pages/ProfilerHub"), { export: "ProfilerHub" });
const WorkspaceFrame = lazy(() => import("./pages/Workspace"), { export: "WorkspaceFrame" });
const DebugWorkspace = lazy(() => import("./debugger/DebugWorkspace"), {
  export: "DebugWorkspace",
});
const StartPage = lazy(() => import("./debugger/StartPage"), { export: "StartPage" });
const Login = lazy(() => import("./auth/Login"), { export: "Login" });
const Signup = lazy(() => import("./auth/Signup"), { export: "Signup" });
const ConfirmEmail = lazy(() => import("./auth/EmailLinks"), { export: "ConfirmEmail" });
const LoginLink = lazy(() => import("./auth/EmailLinks"), { export: "LoginLink" });
const ResetPassword = lazy(() => import("./auth/EmailLinks"), { export: "ResetPassword" });
const Sso = lazy(() => import("./auth/Sso"), { export: "Sso" });
const SignedIn = lazy(() => import("./auth/Sso"), { export: "SignedIn" });
const CliLogin = lazy(() => import("./auth/CliLogin"), { export: "CliLogin" });
const Overview = lazy(() => import("./account/Overview"), { export: "Overview" });
const Tokens = lazy(() => import("./account/Tokens"), { export: "Tokens" });
const Preferences = lazy(() => import("./account/Preferences"), { export: "Preferences" });
const Security = lazy(() => import("./account/Security"), { export: "Security" });
const OrgsPage = lazy(() => import("./orgs/List"), { export: "OrgsPage" });
const OrgPage = lazy(() => import("./orgs/Org"), { export: "OrgPage" });
const OrgDataPage = lazy(() => import("./data/DataPage"), { export: "OrgDataPage" });
const AccountDataPage = lazy(() => import("./data/DataPage"), { export: "AccountDataPage" });
const LocalProfiler = lazy(() => import("./profiler/Workspace"), { export: "LocalProfiler" });
const CloudCapture = lazy(() => import("./profiler/Workspace"), { export: "CloudCapture" });
const MachinesPage = lazy(() => import("./machines/List"), { export: "MachinesPage" });
const MachinePage = lazy(() => import("./machines/Detail"), { export: "MachinePage" });
const AddMachinePage = lazy(() => import("./machines/Add"), { export: "AddPage" });
const KeysPage = lazy(() => import("./machines/Keys"), { export: "KeysPage" });
const FleetWorkspace = lazy(() => import("./fleet/FleetWorkspace"), { export: "FleetWorkspace" });

function CloudCapturePage() {
  const params = useParams<{ id: string }>();
  // Keyed, so following a link to another capture opens it rather than keeping this one.
  return (
    <Show when={params.id} keyed>
      {(id) => <CloudCapture id={id} />}
    </Show>
  );
}

function MachineDetail() {
  const params = useParams<{ id: string }>();
  const id = () => (/^\d{1,15}$/u.test(params.id) ? Number(params.id) : null);
  return (
    <Show when={id()} keyed fallback={<NotFound />}>
      {(each) => <MachinePage id={each} />}
    </Show>
  );
}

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
  return <DebugWorkspace session={params.session} />;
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
 * product and layout. In local mode the shell shows Page not found for cloud-only pages.
 */
export const routes = defineRoutes([
  { path: "/", component: () => <Redirect to="/app" /> },
  { path: "/app", component: Home },

  { path: "/app/login", component: Login },
  { path: "/app/signup", component: Signup },
  { path: "/app/confirm-email", component: ConfirmEmail },
  { path: "/app/login-link", component: LoginLink },
  { path: "/app/reset-password", component: ResetPassword },
  { path: "/app/signed-in", component: SignedIn },
  { path: "/app/sso", component: Sso },
  { path: "/app/cli-login", component: CliLogin },
  { path: "/app/join", component: page("Join a session", 6) },

  { path: "/app/debug", component: () => <Redirect to="/app/debug/start" /> },
  { path: "/app/debug/start", component: StartPage },
  { path: "/app/debug/s/:session", component: DebugSession },

  { path: "/app/profiler", component: ProfilerHub },
  {
    path: "/app/profiler/dashboards/:id",
    component: () => <ProfilerWorkspace what="Dashboard" />,
  },
  { path: "/app/profiler/sessions/:id", component: () => <ProfilerWorkspace what="Session" /> },
  { path: "/app/profiler/captures/:id", component: CloudCapturePage },
  { path: "/app/profiler/local", component: LocalProfiler },
  { path: "/app/profiler/live", component: FleetWorkspace },

  { path: "/app/machines", component: MachinesPage },
  { path: "/app/machines/add", component: AddMachinePage },
  { path: "/app/machines/keys", component: KeysPage },
  { path: "/app/machines/:id", component: MachineDetail },

  { path: "/app/orgs", component: OrgsPage },
  { path: "/app/orgs/:id/data/:tab", component: OrgDataPage },
  { path: "/app/orgs/:id/:section?", component: OrgPage },

  { path: "/app/account", component: Overview },
  { path: "/app/account/security", component: Security },
  { path: "/app/account/tokens", component: Tokens },
  { path: "/app/account/data/:tab", component: AccountDataPage },
  { path: "/app/account/preferences", component: Preferences },

  { path: "/app/metrics/*rest", component: page("Metrics", 11) },
  { path: "/app/logs/*rest", component: page("Logs", 11) },
  { path: "/app/traces/*rest", component: page("Traces", 11) },

  { path: "*rest", component: NotFound },
]);
