import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createContext, createSignal, For, Loading, Show, useContext } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues, useAction } from "../auth/forms";
import { createProject, fetchOrgs, fetchProjects, type Org, type Project } from "../orgs/api";
import { Select, SignedIn } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { SettingsIcon } from "../ui/icons";
import { LoadingState } from "../ui/States";

import orgStyles from "../orgs/orgs.module.css";
import styles from "./projects.module.css";

export interface ProjectsCatalog {
  projects: () => Project[];
  orgs: () => Org[];
  reload: () => Promise<void>;
  openCreate: () => void;
}

const CatalogContext = createContext<ProjectsCatalog>();

export function useProjectsCatalog(): ProjectsCatalog {
  const ctx = useContext(CatalogContext);
  if (!ctx) {
    throw new Error("useProjectsCatalog must be used inside ProjectsShell");
  }
  return ctx;
}

function isProjectActive(pathname: string, id: number): boolean {
  const base = `/app/projects/${id}`;
  return pathname === base || pathname.startsWith(`${base}/`);
}

function CreateProjectDialog(props: {
  open: boolean;
  orgs: Org[];
  onClose: () => void;
  onCreated: (project: Project) => void;
}) {
  const ownedOrgs = () => props.orgs.filter((each) => each.role === "owner");
  const [owner, setOwner] = createSignal("0");
  let form: HTMLFormElement | undefined;

  const create = useAction(async (name: string) => {
    const orgId = owner() === "0" ? null : Number(owner());
    const made = await createProject(name, orgId);
    form?.reset();
    setOwner("0");
    props.onCreated(made);
  });

  return (
    <Dialog open={props.open} onClose={props.onClose} title="New project">
      <form
        ref={(el) => {
          form = el;
        }}
        class={orgStyles.formStack}
        onSubmit={(event) => {
          const value = formValues(event);
          void create.start(value("name"));
        }}
      >
        <Field label="Project name" name="name" maxLength={64} placeholder="payments" />
        <Show when={ownedOrgs().length > 0}>
          <Select
            label="Owner"
            value={owner()}
            options={[
              { value: "0", label: "Personal" },
              ...ownedOrgs().map((each) => ({ value: String(each.id), label: each.name })),
            ]}
            onChange={setOwner}
          />
        </Show>
        <FormError error={create.error()} />
        <div class={orgStyles.actions}>
          <Button type="submit" variant="primary" aria-disabled={aria(create.busy())}>
            Create project
          </Button>
          <Button onClick={() => props.onClose()}>Cancel</Button>
        </div>
      </form>
    </Dialog>
  );
}

/** Persistent master-detail shell for /app/projects: all Personal + Org projects in the sidebar. */
export function ProjectsShell(props: { children?: JSX.Element }) {
  const location = useLocation();
  const navigate = useNavigate();
  const [creating, setCreating] = createSignal(false);

  const load = useLoad(async () => {
    const [allProjects, orgs] = await Promise.all([
      fetchProjects(),
      fetchOrgs().catch(() => [] as Org[]),
    ]);
    const projects = allProjects.filter((each) => each.is_unassigned !== true);
    return { projects, orgs };
  });

  return (
    <SignedIn>
      <Loaded load={load} what="projects">
        {(data) => {
          const personal = () => data().projects.filter((each) => each.org === null);
          const orgGroups = () => {
            const seen = new Map<number, { id: number; name: string; projects: Project[] }>();
            for (const org of data().orgs) {
              seen.set(org.id, { id: org.id, name: org.name, projects: [] });
            }
            for (const proj of data().projects) {
              if (proj.org) {
                const entry = seen.get(proj.org.id) ?? {
                  id: proj.org.id,
                  name: proj.org.name,
                  projects: [],
                };
                entry.projects.push(proj);
                seen.set(proj.org.id, entry);
              }
            }
            return [...seen.values()];
          };

          const catalog: ProjectsCatalog = {
            projects: () => data().projects,
            orgs: () => data().orgs,
            reload: load.reload,
            openCreate: () => setCreating(true),
          };

          return (
            <CatalogContext value={catalog}>
              <div class={styles.masterDetail}>
                <aside class={styles.sidebar}>
                  <div class={styles.sidebarTitle}>Projects</div>
                  <nav class={styles.nav} aria-label="Projects">
                    <div class={styles.navGroup}>
                      <div class={styles.navGroupHeader}>
                        <span class={styles.navGroupLabel}>Personal</span>
                        <a
                          href="/app/projects/personal/settings"
                          class={styles.groupAction}
                          aria-label="Personal settings"
                          title="Personal privacy and storage settings"
                          aria-current={
                            location.pathname === "/app/projects/personal/settings"
                              ? "page"
                              : undefined
                          }
                        >
                          <SettingsIcon />
                        </a>
                      </div>
                      <Show
                        when={personal().length > 0}
                        fallback={<span class={styles.emptyGroup}>No projects</span>}
                      >
                        <For each={personal()}>
                          {(proj) => (
                            <a
                              href={`/app/projects/${proj.id}`}
                              class={styles.navLink}
                              aria-current={
                                isProjectActive(location.pathname, proj.id) ? "page" : undefined
                              }
                            >
                              {proj.name}
                            </a>
                          )}
                        </For>
                      </Show>
                    </div>

                    <For each={orgGroups()}>
                      {(group) => (
                        <div class={styles.navGroup}>
                          <div class={styles.navGroupHeader}>
                            <span class={styles.navGroupLabel}>{group.name}</span>
                            <a
                              href={`/app/orgs/${group.id}`}
                              class={styles.groupAction}
                              aria-label={`${group.name} settings`}
                              title={`${group.name} organization settings`}
                            >
                              <SettingsIcon />
                            </a>
                          </div>
                          <Show
                            when={group.projects.length > 0}
                            fallback={<span class={styles.emptyGroup}>No projects</span>}
                          >
                            <For each={group.projects}>
                              {(proj) => (
                                <a
                                  href={`/app/projects/${proj.id}`}
                                  class={styles.navLink}
                                  aria-current={
                                    isProjectActive(location.pathname, proj.id) ? "page" : undefined
                                  }
                                >
                                  {proj.name}
                                </a>
                              )}
                            </For>
                          </Show>
                        </div>
                      )}
                    </For>
                  </nav>

                  <div class={styles.sidebarFooter}>
                    <Button onClick={() => setCreating(true)}>+ New project</Button>
                  </div>
                </aside>

                <div class={styles.detailPane}>
                  <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
                </div>
              </div>

              <CreateProjectDialog
                open={creating()}
                orgs={data().orgs}
                onClose={() => setCreating(false)}
                onCreated={(made) => {
                  setCreating(false);
                  void load.reload().then(() => navigate(`/app/projects/${made.id}`));
                }}
              />
            </CatalogContext>
          );
        }}
      </Loaded>
    </SignedIn>
  );
}
