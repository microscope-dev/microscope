import { useLocation, useNavigate, useParams } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createContext, createMemo, Loading, Show, useContext } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { SignedIn } from "../auth/SignedIn";
import { dashboardAt } from "../links";
import { fetchProjects, type Project } from "../orgs/api";
import { NotFound } from "../pages/Placeholder";
import { tabCommands, useBreadcrumbs, usePageCommands } from "../shell/chrome";
import { DetailHeader, RouteTabs } from "../ui/MasterDetail";
import { LoadingState } from "../ui/States";

import styles from "./projects.module.css";

export interface ProjectView {
  project: () => Project;
  owner: () => number | null;
  orgId: () => number;
  reload: () => Promise<void>;
}

const ProjectContext = createContext<ProjectView>();

export function useProject(): ProjectView {
  const ctx = useContext(ProjectContext);
  if (!ctx) {
    throw new Error("useProject must be used inside ProjectDetail");
  }
  return ctx;
}

const parseId = (raw: string | undefined): number | null => {
  if (!raw || !/^\d+$/u.test(raw)) {
    return null;
  }
  const n = Number(raw);
  return Number.isSafeInteger(n) && n > 0 ? n : null;
};

export function ProjectDetail(props: { children?: JSX.Element }) {
  return (
    <SignedIn>
      <div class={styles.project}>
        <ProjectPage>{props.children}</ProjectPage>
      </div>
    </SignedIn>
  );
}

function ProjectPage(props: { children?: JSX.Element }) {
  const params = useParams<{ id?: string }>();
  const navigate = useNavigate();
  const location = useLocation();
  const load = useLoad(fetchProjects);
  const target = createMemo(() => parseId(params.id));
  const tab = (href: string, label: string) => ({
    href,
    label,
    current: location.pathname === href,
  });

  return (
    <Loaded load={load} what="project">
      {(projects) => (
        <Show
          when={projects().find((each) => !each.is_unassigned && each.id === target())}
          fallback={<NotFound />}
        >
          {(proj) => {
            const owner = () => proj().org?.id ?? null;
            const orgId = () => proj().org?.id ?? 0;
            const base = () => `/app/projects/${proj().id}`;
            const tabs = () => [
              tab(base(), "Overview"),
              tab(`${base()}/collection`, "Collection"),
              tab(`${base()}/symbols`, "Symbols"),
              tab(`${base()}/settings`, "Settings"),
            ];
            const explore = () => dashboardAt({ org: orgId(), project: proj().id });
            usePageCommands(() => [
              {
                id: "project.explore",
                title: "Explore this project",
                group: "Project",
                keywords: `open dashboards live fleet ${proj().name}`,
                run: () => navigate(explore()),
              },
              ...tabCommands("Project", tabs(), navigate),
            ]);
            useBreadcrumbs(() => ({
              parents: [
                { label: "Projects", href: "/app/projects" },
                { label: proj().name, href: base() },
              ],
              current: tabs().find((item) => item.current)?.label ?? "Overview",
            }));
            const view: ProjectView = {
              project: proj,
              owner,
              orgId,
              reload: load.reload,
            };

            return (
              <ProjectContext value={view}>
                <DetailHeader
                  breadcrumb={proj().org?.name ?? "Personal"}
                  title={proj().name}
                  actions={
                    <a href={explore()} class={styles.primaryLink}>
                      Open in Dashboards
                    </a>
                  }
                />
                <RouteTabs label="Project sections" tabs={tabs()} />
                <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
              </ProjectContext>
            );
          }}
        </Show>
      )}
    </Loaded>
  );
}
