import { useLocation, useNavigate, useParams } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createContext, createEffect, Loading, Show, useContext } from "solid-js";

import { dashboardAt } from "../links";
import type { Project } from "../orgs/api";
import { NotFound } from "../pages/Placeholder";
import { tabCommands, useBreadcrumbs, usePageCommands } from "../shell/chrome";
import { Button } from "../ui/Button";
import { DetailHeader, RouteTabs } from "../ui/MasterDetail";
import { Section } from "../ui/Section";
import { EmptyState, LoadingState } from "../ui/States";
import { useProjectsCatalog } from "./ProjectsShell";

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

/** /app/projects: opens the first project directly, or invites creating the first one. */
export function ProjectsLanding() {
  const catalog = useProjectsCatalog();
  const navigate = useNavigate();

  createEffect(
    () => catalog.projects(),
    (list) => {
      const target = list.find((each) => each.name === "services") ?? list[0];
      if (target) {
        void navigate(`/app/projects/${target.id}`, { replace: true });
      }
    },
  );

  return (
    <Show when={catalog.projects().length === 0}>
      <DetailHeader title="Projects" />
      <Section title="Get started">
        <EmptyState title="No projects yet">
          A project groups related services together with their own recording policy, routing rules,
          and debug symbols.
        </EmptyState>
        <div>
          <Button variant="primary" onClick={() => catalog.openCreate()}>
            Create your first project
          </Button>
        </div>
      </Section>
    </Show>
  );
}

/** Center detail pane for one project: header, horizontal tabs, and sub-route content. */
export function ProjectDetail(props: { children?: JSX.Element }) {
  const params = useParams<{ id?: string }>();
  const navigate = useNavigate();
  const location = useLocation();
  const catalog = useProjectsCatalog();
  const tab = (href: string, label: string) => ({
    href,
    label,
    current: location.pathname === href,
  });

  const project = () => {
    const target = parseId(params.id);
    if (target === null) {
      return null;
    }
    return catalog.projects().find((each) => each.id === target) ?? null;
  };

  return (
    <Show when={project()} fallback={<NotFound />}>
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
          reload: catalog.reload,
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
  );
}
