import { createEffect, createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { isStatus } from "../auth/errors";
import { Field, FormError, formValues, useAction } from "../auth/forms";
import { fetchServices } from "../data/api";
import { ConfirmDialog } from "../data/parts";
import { UnassignedInbox } from "../data/Unassigned";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
import { toast } from "../ui/Toast";
import {
  createProject,
  deleteProject,
  fetchProjects,
  fetchProjectTeams,
  fetchTeams,
  type Grant,
  grantTeam,
  type Permission,
  PERMISSION_LABEL,
  PERMISSIONS,
  type Project,
  type ProjectTeam,
  renameProject,
  revokeTeam,
  type Team,
} from "./api";
import { OrgFrame, Section, Select, useOrg, useOrgIfAny } from "./Frame";

import styles from "./orgs.module.css";

const ACCESS_OPTIONS = PERMISSIONS.map((value) => ({ value, label: PERMISSION_LABEL[value] }));

/**
 * Runs a change to one project. When services refuses because this person's access changed
 * underneath the page, the list and the org load again so it shows what they can do now.
 */
function useProjectAction<A extends unknown[]>(
  project: () => Project,
  onChanged: () => Promise<void>,
  run: (...args: A) => Promise<void>,
) {
  const view = useOrgIfAny();
  return useAction(async (...args: A) => {
    try {
      await run(...args);
    } catch (error) {
      if (isStatus(error, 403) || isStatus(error, 404)) {
        // The row may vanish with the reload, taking its error with it, so say it here too.
        toast({ message: `Your access to ${project().name} has changed.`, tone: "err" });
        void onChanged();
        // They may have been an owner a moment ago.
        void view?.reload();
      }
      throw error;
    }
  });
}

function ProjectRow(props: {
  project: Project;
  showAccess: boolean;
  onChanged: () => Promise<void>;
}) {
  const [editing, setEditing] = createSignal(false);
  const [deleting, setDeleting] = createSignal(false);
  const rename = useProjectAction(
    () => props.project,
    props.onChanged,
    async (name: string) => {
      await renameProject(props.project.id, name);
      setEditing(false);
      await props.onChanged();
    },
  );
  const remove = useProjectAction(
    () => props.project,
    props.onChanged,
    async () => {
      await deleteProject(props.project.id);
      setDeleting(false);
      await props.onChanged();
    },
  );
  // Admins of a project may rename or delete it, whether they own the org or not.
  const admin = () => props.project.permission === "admin";
  return (
    <li class={styles.row}>
      <Show
        when={editing()}
        fallback={
          <>
            <span class={styles.grow}>
              <a href={`/app/projects/${props.project.id}`}>{props.project.name}</a>
              <Show when={props.showAccess}>
                <span class={styles.muted}>
                  Your access: {PERMISSION_LABEL[props.project.permission]}
                </span>
              </Show>
            </span>
            <Show when={admin()}>
              <div class={styles.actions}>
                <Button
                  aria-label={`Rename ${props.project.name}`}
                  onClick={() => setEditing(true)}
                >
                  Rename
                </Button>
                <Button
                  variant="danger"
                  aria-label={`Delete ${props.project.name}`}
                  onClick={() => setDeleting(true)}
                >
                  Delete
                </Button>
              </div>
            </Show>
          </>
        }
      >
        <form
          class={styles.inline}
          onSubmit={(event) => {
            const value = formValues(event);
            void rename.start(value("name"));
          }}
        >
          {/* The name as the form opened, so a reload does not wipe what is typed. */}
          <Field
            label="Project name"
            name="name"
            value={untrack(() => props.project.name)}
            maxLength={64}
          />
          <Button type="submit" variant="primary" aria-disabled={aria(rename.busy())}>
            Save
          </Button>
          <Button onClick={() => setEditing(false)}>Cancel</Button>
        </form>
      </Show>
      <FormError error={rename.error()} />
      <ConfirmDialog
        open={deleting()}
        title="Delete project?"
        body={`Delete "${props.project.name}"? This cannot be undone.`}
        confirmLabel="Delete"
        busy={remove.busy()}
        error={remove.error()}
        onConfirm={() => void remove.start()}
        onClose={() => setDeleting(false)}
      />
    </li>
  );
}

const current = (found: ProjectTeam[], team: Team): Grant | "none" =>
  found.find((each) => each.team.id === team.id)?.permission ?? "none";

/** One project's row in the grant matrix: a select per team. */
function GrantRow(props: { project: Project; teams: Team[]; onChanged: () => Promise<void> }) {
  const grants = useLoad(() => fetchProjectTeams(props.project.id));
  const change = useProjectAction(
    () => props.project,
    props.onChanged,
    async (team: Team, to: Permission) => {
      if (to === "none") {
        await revokeTeam(props.project.id, team.id);
      } else {
        await grantTeam(props.project.id, team.id, to);
      }
      await grants.reload();
      await props.onChanged();
    },
  );
  return (
    <tr>
      <th scope="row">
        {props.project.name}
        <FormError error={change.error()} />
      </th>
      <For each={props.teams}>
        {(team) => (
          <td>
            <Loaded load={grants} what="access">
              {(found) => (
                <Select
                  label={`${team.name} access to ${props.project.name}`}
                  hideLabel
                  value={current(found(), team)}
                  options={ACCESS_OPTIONS}
                  disabled={change.busy()}
                  onChange={(to) => void change.start(team, to)}
                />
              )}
            </Loaded>
          </td>
        )}
      </For>
    </tr>
  );
}

function GrantMatrix(props: {
  projects: Project[];
  teams: Team[];
  onChanged: () => Promise<void>;
}) {
  const view = useOrg();
  return (
    <Section title="Team access">
      <p class={styles.muted}>
        Members get the most of the base permission ({PERMISSION_LABEL[view.org().base_permission]})
        and any grant to a team they are on.
      </p>
      <Show
        when={props.teams.length > 0}
        fallback={
          <p class={styles.muted}>
            Make a team on the <a href={`/app/orgs/${view.org().id}/teams`}>Teams page</a> to grant
            it access.
          </p>
        }
      >
        <div class={styles.scroll}>
          <table class={styles.table} aria-label="Team access">
            <thead>
              <tr>
                <th scope="col">Project</th>
                <For each={props.teams}>{(team) => <th scope="col">{team.name}</th>}</For>
              </tr>
            </thead>
            <tbody>
              {/* Keyed by ID, so a reload keeps each row and its grants. */}
              <For each={props.projects} keyed={(each) => each.id}>
                {(project) => (
                  <GrantRow project={project()} teams={props.teams} onChanged={props.onChanged} />
                )}
              </For>
            </tbody>
          </table>
        </div>
      </Show>
    </Section>
  );
}

function NewProject(props: { orgId: number | null; onMade: () => Promise<void> }) {
  const view = useOrgIfAny();
  let form: HTMLFormElement | undefined;
  const create = useAction(async (name: string) => {
    try {
      await createProject(name, props.orgId);
    } catch (error) {
      if (isStatus(error, 403) && view) {
        void view.reload();
      }
      throw error;
    }
    form?.reset();
    await props.onMade();
  });
  return (
    <Section title="New project">
      <form
        ref={(element) => {
          form = element;
        }}
        class={styles.inline}
        onSubmit={(event) => {
          const value = formValues(event);
          void create.start(value("name"));
        }}
      >
        <Field label="Project name" name="name" maxLength={64} />
        <Button type="submit" variant="primary" aria-disabled={aria(create.busy())}>
          Create project
        </Button>
        <FormError error={create.error()} />
      </form>
    </Section>
  );
}

function Inbox() {
  const view = useOrg();
  const found = useLoad(() => fetchServices(view.org().id));
  return (
    <Section title="Unassigned services">
      <Loaded load={found} what="unassigned services">
        {(data) => (
          <UnassignedInbox
            owner={view.org().id}
            programs={data().unassigned}
            projects={data().projects}
            onChanged={found.reload}
          />
        )}
      </Loaded>
    </Section>
  );
}

function ProjectsBody() {
  const view = useOrg();
  const all = useLoad(fetchProjects);
  const teams = useLoad(() => fetchTeams(view.org().id));
  // An owner may admin every project, so a change of role changes which they can admin.
  createEffect(
    () => view.org().role,
    (role, before) => {
      if (before !== undefined && role !== before) {
        void all.reload();
      }
    },
  );
  const mine = (projects: Project[]) =>
    projects.filter((each) => each.org?.id === view.org().id && each.is_unassigned !== true);
  return (
    <Loaded load={all} what="projects">
      {(found) => (
        <>
          <Section title="Projects">
            <Show
              when={mine(found()).length > 0}
              fallback={
                <EmptyState title="No projects you can see">
                  {view.owner() ? "Make one below." : "An owner can give one of your teams access."}
                </EmptyState>
              }
            >
              <ul class={styles.list} aria-label="Projects">
                <For each={mine(found())} keyed={(each) => each.id}>
                  {(project) => (
                    <ProjectRow project={project()} showAccess onChanged={all.reload} />
                  )}
                </For>
              </ul>
            </Show>
          </Section>
          <Show when={mine(found()).some((each) => each.permission === "admin")}>
            <Loaded load={teams} what="teams">
              {(list) => (
                <GrantMatrix
                  projects={mine(found()).filter((each) => each.permission === "admin")}
                  teams={list()}
                  onChanged={all.reload}
                />
              )}
            </Loaded>
          </Show>
          <Show when={view.owner()}>
            <NewProject orgId={view.org().id} onMade={all.reload} />
            <Inbox />
          </Show>
        </>
      )}
    </Loaded>
  );
}

/** /app/orgs/:id/projects: projects, which teams can reach them, and unassigned services. */
export function ProjectsPage(props: { id: number }) {
  return (
    <OrgFrame id={props.id} section="projects">
      <ProjectsBody />
    </OrgFrame>
  );
}
