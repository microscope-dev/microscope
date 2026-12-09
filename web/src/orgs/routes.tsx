import type { RouteDefinition } from "@solidjs/router";
import { lazy } from "solid-js";

import { OrgDetail } from "./OrgDetail";
import { OrgsLanding, OrgsShell } from "./OrgsShell";

const InvitationsPage = lazy(() => import("./Invitations"), { export: "InvitationsPage" });
const OrgMembers = lazy(() => import("./Members"), { export: "OrgMembers" });
const OrgTeams = lazy(() => import("./Teams"), { export: "OrgTeams" });
const OrgProjects = lazy(() => import("./Projects"), { export: "OrgProjects" });
const OrgData = lazy(() => import("../data/DataPage"), { export: "OrgData" });
const OrgSso = lazy(() => import("./Sso"), { export: "OrgSso" });
const OrgSettings = lazy(() => import("./Settings"), { export: "OrgSettings" });

export const routes: readonly RouteDefinition[] = [
  {
    path: "/",
    component: OrgsShell,
    children: [
      { path: "/", component: OrgsLanding },
      { path: "/invitations", component: InvitationsPage },
      {
        path: "/:id",
        component: OrgDetail,
        children: [
          { path: "/", component: OrgMembers },
          { path: "/teams", component: OrgTeams },
          { path: "/projects", component: OrgProjects },
          { path: "/data/:tab", component: OrgData },
          { path: "/sso", component: OrgSso },
          { path: "/settings", component: OrgSettings },
        ],
      },
    ],
  },
];
