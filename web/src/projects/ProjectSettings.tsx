import { useNavigate } from "@solidjs/router";
import { createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues, useAction } from "../auth/forms";
import { SavedBadge, useSavedFlash } from "../data/parts";
import {
  deleteProject,
  fetchProjectTeams,
  fetchTeams,
  type Grant,
  grantTeam,
  type Permission,
  PERMISSION_LABEL,
  PERMISSIONS,
  type ProjectTeam,
  renameProject,
  revokeTeam,
  type Team,
} from "../orgs/api";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
import { useProject } from "./ProjectDetail";

import styles from "../ui/page.module.css";

const ACCESS_OPTIONS = PERMISSIONS.map((value) => ({ value, label: PERMISSION_LABEL[value] }));

const currentGrant = (found: ProjectTeam[], team: Team): Grant | "none" =>
  found.find((each) => each.team.id === team.id)?.permission ?? "none";

function TeamAccessSection(props: { orgId: number; projectId: number }) {
  const saved = useSavedFlash<number>();
  const load = useLoad(async () => {
    const [teams, grants] = await Promise.all([
      fetchTeams(props.orgId),
      fetchProjectTeams(props.projectId),
    ]);
    return { teams, grants };
  });

  const change = useAction(async (team: Team, to: Permission) => {
    saved.clear();
    if (to === "none") {
      await revokeTeam(props.projectId, team.id);
    } else {
      await grantTeam(props.projectId, team.id, to);
    }
    await load.reload();
    saved.flash(team.id);
  });

  return (
    <Section title="Team access">
      <Loaded load={load} what="team access">
        {(data) => (
          <Show
            when={data().teams.length > 0}
            fallback={
              <p class={styles.muted}>
                No teams yet. Create a team in{" "}
                <a href={`/app/orgs/${props.orgId}/teams`}>Org settings</a> to grant access.
              </p>
            }
          >
            <ul class={styles.list} aria-label="Team access">
              <For each={data().teams}>
                {(team) => (
                  <li class={styles.row}>
                    <span class={styles.grow}>{team.name}</span>
                    <span class={styles.cellInline}>
                      <Select
                        label={`Access for ${team.name}`}
                        hideLabel
                        value={currentGrant(data().grants, team)}
                        options={ACCESS_OPTIONS}
                        disabled={change.busy()}
                        onChange={(to) => void change.start(team, to)}
                      />
                      <SavedBadge show={saved.saved() === team.id} />
                    </span>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
      <FormError error={change.error()} />
    </Section>
  );
}

export function ProjectSettings(props: { projectId: number }) {
  const ctx = useProject();
  const navigate = useNavigate();
  const [deleting, setDeleting] = createSignal(false);
  const [typed, setTyped] = createSignal("");
  const matches = () => typed() === ctx.project().name;
  const saved = useSavedFlash();

  const rename = useAction(async (name: string) => {
    saved.clear();
    await renameProject(props.projectId, name);
    await ctx.reload();
    saved.flash(true);
  });

  const remove = useAction(async () => {
    await deleteProject(props.projectId);
    setDeleting(false);
    void navigate("/app/projects", { replace: true });
  });

  return (
    <>
      <Show when={ctx.project().org}>
        {(org) => <TeamAccessSection orgId={org().id} projectId={props.projectId} />}
      </Show>
      <Section title="Settings">
        <form
          class={styles.formStack}
          onSubmit={(event) => {
            const value = formValues(event);
            void rename.start(value("name"));
          }}
        >
          <div class={styles.inline}>
            <Field
              label="Project name"
              name="name"
              value={untrack(() => ctx.project().name)}
              maxLength={64}
            />
            <Button type="submit" variant="primary" aria-disabled={aria(rename.busy())}>
              Save
            </Button>
            <SavedBadge show={saved.saved() !== null} />
          </div>
          <FormError error={rename.error()} />
        </form>
        <div class={styles.row}>
          <span class={styles.grow}>
            <span class={styles.muted}>
              Deleting this project also removes its routing rules and upload tokens.
            </span>
          </span>
          <Button
            variant="danger"
            onClick={() => {
              setTyped("");
              remove.setError(null);
              setDeleting(true);
            }}
          >
            Delete project
          </Button>
        </div>
        <Dialog open={deleting()} title="Delete project?" onClose={() => setDeleting(false)}>
          <form
            class={styles.formStack}
            onSubmit={(event) => {
              event.preventDefault();
              if (matches()) void remove.start();
            }}
          >
            <p class={styles.muted}>
              This permanently deletes the project, its routing rules and its upload tokens.
            </p>
            <Field
              label={`Type ${ctx.project().name} to confirm`}
              name="confirm"
              value={typed()}
              onInput={setTyped}
              autofocus
            />
            <FormError error={remove.error()} />
            <div class={styles.actions}>
              <Button type="submit" variant="danger" disabled={!matches() || remove.busy()}>
                Delete
              </Button>
              <Button onClick={() => setDeleting(false)}>Cancel</Button>
            </div>
          </form>
        </Dialog>
      </Section>
    </>
  );
}
