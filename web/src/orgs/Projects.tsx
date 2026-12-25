import { useNavigate } from "@solidjs/router";
import { For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues } from "../auth/forms";
import { UnknownProjects } from "../projects/UnknownProjects";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { EmptyState } from "../ui/States";
import { createProject, fetchProjects, PERMISSION_LABEL, type Project } from "./api";
import { useOrg, useOrgAction } from "./context";

import styles from "../ui/page.module.css";

function NewProject() {
  const view = useOrg();
  const navigate = useNavigate();
  const create = useOrgAction(async (name: string) => {
    const made = await createProject(name, view.org().id);
    // Its own page walks through connecting a machine and routing services into it.
    navigate(`/app/projects/${made.id}`);
  });
  return (
    <Section title="New project">
      <form
        class={styles.inline}
        onSubmit={(event) => {
          const value = formValues(event);
          void create.start(value("name"));
        }}
      >
        <Field label="Project name" name="name" maxLength={64} placeholder="payments" />
        <Button type="submit" variant="primary" aria-disabled={aria(create.busy())}>
          Create project
        </Button>
        <FormError error={create.error()} />
      </form>
    </Section>
  );
}

function ProjectList(props: { projects: Project[] }) {
  const view = useOrg();
  return (
    <Show
      when={props.projects.length > 0}
      fallback={
        <EmptyState title={view.owner() ? "No projects yet" : "No projects you can see"}>
          {view.owner()
            ? "Make one below. A project groups services with their own recording policy."
            : "An owner can give one of your teams access."}
        </EmptyState>
      }
    >
      <ul class={styles.list} aria-label="Projects">
        <For each={props.projects}>
          {(project) => (
            <li class={styles.row}>
              <span class={styles.grow}>
                <a href={`/app/projects/${project.id}`}>{project.name}</a>
              </span>
              <span class={styles.muted}>Your access: {PERMISSION_LABEL[project.permission]}</span>
            </li>
          )}
        </For>
      </ul>
    </Show>
  );
}

/** /app/orgs/:id/projects: the org's projects you can see, and for owners, a way to add one. */
export function OrgProjects() {
  const view = useOrg();
  const all = useLoad(fetchProjects);
  const mine = (projects: Project[]) =>
    projects.filter((each) => each.org?.id === view.org().id && each.is_unassigned !== true);
  return (
    <>
      <Section title="Projects">
        <p class={styles.muted}>
          Open a project to change its routing, symbols, and which teams can reach it.
        </p>
        <Loaded load={all} what="projects">
          {(found) => <ProjectList projects={mine(found())} />}
        </Loaded>
      </Section>
      <Show when={view.owner()}>
        <UnknownProjects
          owners={[{ org: view.org().id, name: view.org().name, canCreateProject: true }]}
          onCreated={() => void all.reload()}
        />
        <NewProject />
      </Show>
    </>
  );
}
