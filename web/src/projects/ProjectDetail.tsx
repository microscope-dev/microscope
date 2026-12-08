import { useLocation, useNavigate, useParams } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createContext, createEffect, For, Loading, Show, useContext } from "solid-js";

import { profilerAt } from "../links";
import type { Project } from "../orgs/api";
import { Section } from "../orgs/Frame";
import { NotFound } from "../pages/Placeholder";
import { Button } from "../ui/Button";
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
      <div class={styles.header}>
        <div class={styles.headerText}>
          <h1 class={styles.pageTitle}>Projects</h1>
        </div>
      </div>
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
  const location = useLocation();
  const catalog = useProjectsCatalog();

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
          { href: base(), label: "Overview" },
          { href: `${base()}/collection`, label: "Collection" },
          { href: `${base()}/symbols`, label: "Symbols" },
          { href: `${base()}/settings`, label: "Settings" },
        ];
        const profilerHref = () =>
          profilerAt({
            filter: [{ key: "microscope.project", value: proj().name }],
            ...(orgId() === 0 ? {} : { org: orgId() }),
          });
        const view: ProjectView = {
          project: proj,
          owner,
          orgId,
          reload: catalog.reload,
        };

        return (
          <ProjectContext value={view}>
            <div class={styles.header}>
              <div class={styles.headerText}>
                <span class={styles.breadcrumb}>{proj().org?.name ?? "Personal"}</span>
                <h1 class={styles.pageTitle}>{proj().name}</h1>
              </div>
              <div class={styles.headerActions}>
                <a href={profilerHref()} class={styles.primaryLink}>
                  Open in Profiler
                </a>
                <a href="/app/debug/start" class={styles.secondaryLink}>
                  Debug
                </a>
              </div>
            </div>
            <nav class={styles.tabs} aria-label="Project sections">
              <For each={tabs()}>
                {(tab) => (
                  <a
                    href={tab.href}
                    class={styles.tab}
                    aria-current={location.pathname === tab.href ? "page" : undefined}
                  >
                    {tab.label}
                  </a>
                )}
              </For>
            </nav>
            <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
          </ProjectContext>
        );
      }}
    </Show>
  );
}
