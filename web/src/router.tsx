import { createRouter, defineRoutes } from "@solidjs/router";

import { type AppHistory, BASE_PREFIX, createBrowserHistory, HistoryContext } from "./history";
import {
  AccountPage,
  OrgDetailPage,
  OrgsIndexPage,
  PersonalDataPage,
  PersonalProjectsPage,
  PreferencesPage,
} from "./ui/AccountPages";
import { CliLogin } from "./ui/CliLogin";
import { DashboardRoute, RecordedSessionPageRoute } from "./ui/dashboards/DashboardRoutes";
import { DebugIndexRedirect, DebugStartPage } from "./ui/DebugStartPage";
import { Frame } from "./ui/Frame";
import { HomePage } from "./ui/HomePage";
import { Join } from "./ui/Join";
import { MachinesPage } from "./ui/machines/MachinesPage";
import { ProfilerHub } from "./ui/profiler/ProfilerHub";
import {
  EmailLink,
  OrgSignIn,
  ProfileRoute,
  RootRedirect,
  SessionRoute,
  SignedIn,
} from "./ui/Routes";
import { Workspace } from "./ui/Workspace";

export {
  type AppHistory,
  createBrowserHistory,
  createMemoryHistory,
  type HistoryAction,
  HistoryContext,
  type HistoryLocation,
  toHref,
  useHistory,
} from "./history";

export const routes = defineRoutes([
  { path: "/", component: RootRedirect },
  { path: "/app", component: HomePage },

  // Auth & Join
  { path: "/app/login", component: AccountPage },
  { path: "/app/signup", component: AccountPage },
  { path: "/app/join", component: Join },
  { path: "/app/confirm-email", component: () => <EmailLink link="confirm" /> },
  { path: "/app/login-link", component: () => <EmailLink link="login" /> },
  { path: "/app/reset-password", component: () => <EmailLink link="reset" /> },
  { path: "/app/signed-in", component: SignedIn },
  { path: "/app/cli-login", component: CliLogin },
  { path: "/app/sso", component: OrgSignIn },

  // Debugger
  { path: "/app/debug", component: DebugIndexRedirect },
  { path: "/app/debug/start", component: DebugStartPage },
  {
    path: "/app/debug/s/:session",
    component: SessionRoute,
    children: [
      { path: "/", component: Workspace },
      { path: "/live", component: Workspace },
      { path: "/stop/:stop/t/:thread/f/:frame", component: Workspace },
      { path: "/stop/:stop/task/:task/f/:frame", component: Workspace },
    ],
  },

  // Profiler
  { path: "/app/profiler", component: () => <ProfilerHub tab="dashboards" /> },
  { path: "/app/profiler/sessions", component: () => <ProfilerHub tab="sessions" /> },
  { path: "/app/profiler/captures", component: () => <ProfilerHub tab="captures" /> },
  { path: "/app/profiler/record", component: () => <ProfilerHub tab="record" /> },
  { path: "/app/profiler/dashboards/:dashboard", component: DashboardRoute },
  { path: "/app/profiler/sessions/:session", component: RecordedSessionPageRoute },
  { path: "/app/profiler/captures/:profile", component: ProfileRoute },

  // Machines
  { path: "/app/machines", component: () => <MachinesPage view="overview" /> },
  { path: "/app/machines/list", component: () => <MachinesPage view="list" /> },
  { path: "/app/machines/add", component: () => <MachinesPage view="add" /> },
  { path: "/app/machines/keys", component: () => <MachinesPage view="keys" /> },
  { path: "/app/machines/keys/new", component: () => <MachinesPage view="newkey" /> },

  // Account, Projects, Organizations & Data Policy
  { path: "/app/account", component: AccountPage },
  { path: "/app/account/projects", component: PersonalProjectsPage },
  { path: "/app/projects", component: PersonalProjectsPage },
  { path: "/app/account/data", component: PersonalDataPage },
  { path: "/app/account/data/:tab", component: PersonalDataPage },
  { path: "/app/account/preferences", component: PreferencesPage },
  { path: "/app/orgs", component: OrgsIndexPage },
  { path: "/app/orgs/:org", component: () => <OrgDetailPage /> },
  { path: "/app/orgs/:org/data", component: () => <OrgDetailPage forceSection="data" /> },
  { path: "/app/orgs/:org/data/:tab", component: () => <OrgDetailPage forceSection="data" /> },
  { path: "/app/orgs/:org/:section", component: () => <OrgDetailPage /> },
]);

export function AppRouter(props: { history?: AppHistory }) {
  const history = props.history ?? createBrowserHistory();
  const Router = createRouter({
    routes,
    ...(BASE_PREFIX === "" ? {} : { base: BASE_PREFIX }),
    history,
  });
  return (
    <HistoryContext value={history}>
      <Router>{(section) => <Frame>{section.children}</Frame>}</Router>
    </HistoryContext>
  );
}
