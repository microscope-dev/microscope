import { createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues } from "../auth/forms";
import { ConfirmDialog } from "../data/parts";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
import { EmptyState } from "../ui/States";
import {
  addToTeam,
  createTeam,
  deleteTeam,
  fetchMembers,
  fetchTeamMembers,
  fetchTeams,
  type Member,
  removeFromTeam,
  renameTeam,
  type Team,
} from "./api";
import { useOrg, useOrgAction } from "./context";

import styles from "../ui/page.module.css";

function TeamMembers(props: { team: Team; members: () => Member[] }) {
  const view = useOrg();
  const inTeam = useLoad(() => fetchTeamMembers(view.org().id, props.team.id));
  const [picked, setPicked] = createSignal("");
  const add = useOrgAction(async (user: number) => {
    await addToTeam(view.org().id, props.team.id, user);
    setPicked("");
    await inTeam.reload();
  });
  const remove = useOrgAction(async (user: number) => {
    await removeFromTeam(view.org().id, props.team.id, user);
    await inTeam.reload();
  });
  return (
    <Loaded load={inTeam} what={`${props.team.name}'s members`}>
      {(found) => {
        const outside = () =>
          props.members().filter((member) => !found().some((each) => each.id === member.id));
        return (
          <>
            <Show
              when={found().length > 0}
              fallback={<p class={styles.muted}>Nobody is on this team yet.</p>}
            >
              <ul class={styles.list} aria-label={`Members of ${props.team.name}`}>
                <For each={found()}>
                  {(member) => (
                    <li class={styles.row}>
                      <span class={styles.grow}>{member.username}</span>
                      <Show when={view.owner()}>
                        <Button
                          aria-label={`Remove ${member.username} from ${props.team.name}`}
                          aria-disabled={aria(remove.busy())}
                          onClick={() => void remove.start(member.id)}
                        >
                          Remove
                        </Button>
                      </Show>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
            <Show when={view.owner() && outside().length > 0}>
              <div class={styles.actions}>
                <Select
                  label={`Add to ${props.team.name}`}
                  value={picked()}
                  options={[
                    { value: "", label: "Choose a member" },
                    ...outside().map((member) => ({
                      value: String(member.id),
                      label: member.username,
                    })),
                  ]}
                  onChange={setPicked}
                />
                <Button
                  aria-disabled={aria(add.busy() || picked() === "")}
                  onClick={() => {
                    if (picked() !== "") {
                      void add.start(Number(picked()));
                    }
                  }}
                >
                  Add
                </Button>
              </div>
            </Show>
            <FormError error={add.error() ?? remove.error()} />
          </>
        );
      }}
    </Loaded>
  );
}

function TeamCard(props: { team: Team; members: () => Member[]; onChanged: () => Promise<void> }) {
  const view = useOrg();
  const [editing, setEditing] = createSignal(false);
  const [deleting, setDeleting] = createSignal(false);
  const rename = useOrgAction(async (name: string) => {
    await renameTeam(view.org().id, props.team.id, name);
    setEditing(false);
    await props.onChanged();
  });
  const remove = useOrgAction(async () => {
    await deleteTeam(view.org().id, props.team.id);
    setDeleting(false);
    await props.onChanged();
  });
  return (
    <Section title={props.team.name}>
      <Show when={view.owner()}>
        <Show
          when={editing()}
          fallback={
            <div class={styles.actions}>
              <Button aria-label={`Rename ${props.team.name}`} onClick={() => setEditing(true)}>
                Rename
              </Button>
              <Button
                variant="danger"
                aria-label={`Delete ${props.team.name}`}
                onClick={() => setDeleting(true)}
              >
                Delete
              </Button>
            </div>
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
              label="Team name"
              name="name"
              value={untrack(() => props.team.name)}
              maxLength={64}
              autofocus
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
          title={`Delete ${props.team.name}?`}
          body="Its members stay in the organization, but lose the project access the team gave them."
          confirmLabel="Delete team"
          busy={remove.busy()}
          error={remove.error()}
          onConfirm={() => void remove.start()}
          onClose={() => setDeleting(false)}
        />
      </Show>
      <TeamMembers team={props.team} members={props.members} />
    </Section>
  );
}

function NewTeam(props: { onMade: () => Promise<void> }) {
  const view = useOrg();
  let form: HTMLFormElement | undefined;
  const create = useOrgAction(async (name: string) => {
    await createTeam(view.org().id, name);
    form?.reset();
    await props.onMade();
  });
  return (
    <Section title="New team">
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
        <Field label="Team name" name="name" maxLength={64} placeholder="backend" />
        <Button type="submit" variant="primary" aria-disabled={aria(create.busy())}>
          Create team
        </Button>
        <FormError error={create.error()} />
      </form>
    </Section>
  );
}

/** /app/orgs/:id/teams: teams and who is on them. */
export function OrgTeams() {
  const view = useOrg();
  const teams = useLoad(() => fetchTeams(view.org().id));
  const members = useLoad(() => fetchMembers(view.org().id));
  return (
    <>
      <p class={styles.muted}>
        Teams group members so a project can grant them access together. Give a team access from the
        project's Settings page.
      </p>
      <Show when={view.owner()}>
        <NewTeam onMade={teams.reload} />
      </Show>
      <Loaded load={members} what="members">
        {(everyone) => (
          <Loaded load={teams} what="teams">
            {(found) => (
              <Show
                when={found().length > 0}
                fallback={
                  <EmptyState title="No teams yet">
                    {view.owner() ? "Make one above." : "An owner can make one."}
                  </EmptyState>
                }
              >
                {/* Keyed by ID, so a reload keeps each card, its members, and any edit in it. */}
                <For each={found()} keyed={(each) => each.id}>
                  {(team) => <TeamCard team={team()} members={everyone} onChanged={teams.reload} />}
                </For>
              </Show>
            )}
          </Loaded>
        )}
      </Loaded>
    </>
  );
}
