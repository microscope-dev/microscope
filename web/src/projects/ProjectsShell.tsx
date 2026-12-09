import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createContext, createSignal, For, Loading, Show, useContext } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues, useAction } from "../auth/forms";
import { SignedIn } from "../auth/SignedIn";
import { createProject, fetchOrgs, fetchProjects, type Org, type Project } from "../orgs/api";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { SettingsIcon } from "../ui/icons";
import {
  isUnder,
  MasterDetail,
  NavEmpty,
  NavGroup,
  NavGroupAction,
  NavLink,
} from "../ui/MasterDetail";
import { Select } from "../ui/Select";
import { LoadingState } from "../ui/States";

import pageStyles from "../ui/page.module.css";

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

const PERSONAL_SETTINGS = "/app/projects/personal/settings";

function ProjectLinks(props: { projects: Project[] }) {
  const location = useLocation();
  return (
    <Show when={props.projects.length > 0} fallback={<NavEmpty>No projects</NavEmpty>}>
      <For each={props.projects}>
        {(proj) => (
          <NavLink
            href={`/app/projects/${proj.id}`}
            current={isUnder(location.pathname, `/app/projects/${proj.id}`)}
          >
            {proj.name}
          </NavLink>
        )}
      </For>
    </Show>
  );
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
        class={pageStyles.formStack}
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
        <div class={pageStyles.actions}>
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
              <MasterDetail
                title="Projects"
                navLabel="Projects"
                nav={
                  <>
                    <NavGroup
                      label="Personal"
                      action={
                        <NavGroupAction
                          href={PERSONAL_SETTINGS}
                          label="Personal settings"
                          title="Personal privacy and storage settings"
                          current={location.pathname === PERSONAL_SETTINGS}
                        >
                          <SettingsIcon />
                        </NavGroupAction>
                      }
                    >
                      <ProjectLinks projects={personal()} />
                    </NavGroup>
                    <For each={orgGroups()}>
                      {(group) => (
                        <NavGroup
                          label={group.name}
                          action={
                            <NavGroupAction
                              href={`/app/orgs/${group.id}`}
                              label={`${group.name} settings`}
                              title={`${group.name} organization settings`}
                              current={false}
                            >
                              <SettingsIcon />
                            </NavGroupAction>
                          }
                        >
                          <ProjectLinks projects={group.projects} />
                        </NavGroup>
                      )}
                    </For>
                  </>
                }
                footer={<Button onClick={() => setCreating(true)}>+ New project</Button>}
              >
                <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
              </MasterDetail>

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
