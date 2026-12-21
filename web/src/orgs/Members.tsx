import { For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { errorMessage, isStatus } from "../auth/errors";
import { Field, FormError, formValues } from "../auth/forms";
import { useSession } from "../shell/account";
import { usePageCommands } from "../shell/pageCommands";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
import {
  cancelInvitation,
  fetchInvitations,
  fetchMembers,
  type Invitation,
  invite,
  type Member,
  removeMember,
  type Role,
  ROLE_LABEL,
  ROLES,
  setRole,
} from "./api";
import { useOrg, useOrgAction } from "./context";

import styles from "../ui/page.module.css";

const ROLE_OPTIONS = ROLES.map((value) => ({ value, label: ROLE_LABEL[value] }));

const count = (n: number, one: string) => `${n} ${one}${n === 1 ? "" : "s"}`;

function MemberList(props: { members: () => Member[]; onChanged: () => Promise<void> }) {
  const view = useOrg();
  const session = useSession();
  const owners = () => props.members().filter((each) => each.role === "owner").length;
  const change = useOrgAction(async (member: Member, to: Role) => {
    await setRole(view.org().id, member.id, to);
    await props.onChanged();
    if (member.username === session.account()?.username) {
      await view.reload();
    }
  });
  const remove = useOrgAction(async (member: Member) => {
    await removeMember(view.org().id, member.id);
    await props.onChanged();
  });
  const busy = () => change.busy() || remove.busy();
  // services keeps at least one owner; say why instead of letting the request fail.
  const lastOwner = (member: Member) => member.role === "owner" && owners() <= 1;

  return (
    <>
      <ul class={styles.list} aria-label="Members">
        {/* Keyed by ID, so a reload keeps each row and the focus in it. */}
        <For each={props.members()} keyed={(each) => each.id}>
          {(member) => {
            const me = () => member().username === session.account()?.username;
            return (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>
                    {member().username}
                    {me() ? " (you)" : ""}
                  </span>
                  <Show when={view.owner() && lastOwner(member())}>
                    <span class={styles.muted}>The only owner</span>
                  </Show>
                </span>
                <Show
                  when={view.owner()}
                  fallback={<span class={styles.muted}>{ROLE_LABEL[member().role]}</span>}
                >
                  <div class={styles.actions}>
                    <Select
                      label={`Role for ${member().username}`}
                      hideLabel
                      value={member().role}
                      options={ROLE_OPTIONS}
                      disabled={busy() || lastOwner(member())}
                      onChange={(to) => void change.start(member(), to)}
                    />
                    <Show when={!me()}>
                      <Button
                        variant="danger"
                        aria-label={`Remove ${member().username}`}
                        aria-disabled={aria(busy())}
                        onClick={() => {
                          // Never remove someone while their role is still changing.
                          if (!busy()) {
                            void remove.start(member());
                          }
                        }}
                      >
                        Remove
                      </Button>
                    </Show>
                  </div>
                </Show>
              </li>
            );
          }}
        </For>
      </ul>
      <FormError error={change.error() ?? remove.error()} />
    </>
  );
}

function Pending(props: { invitations: () => Invitation[]; onChanged: () => Promise<void> }) {
  const view = useOrg();
  const cancel = useOrgAction(async (user: number) => {
    await cancelInvitation(view.org().id, user);
    await props.onChanged();
  });
  return (
    <>
      <Show
        when={props.invitations().length > 0}
        fallback={<p class={styles.muted}>No invitations are waiting.</p>}
      >
        <ul class={styles.list} aria-label="Pending invitations">
          <For each={props.invitations()}>
            {(each) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>{each.username}</span>
                  <span class={styles.muted}>Invited as {ROLE_LABEL[each.role].toLowerCase()}</span>
                </span>
                <Button
                  aria-label={`Cancel invitation for ${each.username}`}
                  aria-disabled={aria(cancel.busy())}
                  onClick={() => void cancel.start(each.user_id)}
                >
                  Cancel
                </Button>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <FormError error={cancel.error()} />
    </>
  );
}

function InviteForm(props: { onSent: () => Promise<void> }) {
  const view = useOrg();
  let form: HTMLFormElement | undefined;
  usePageCommands(() => [
    {
      id: "org.invite",
      title: "Invite a member",
      group: "Organization",
      keywords: "send invitation teammate user",
      run: () => form?.querySelector<HTMLInputElement>('input[name="username"]')?.focus(),
    },
  ]);
  const send = useOrgAction(async (username: string, as: Role) => {
    try {
      await invite(view.org().id, username, as);
    } catch (error) {
      // An unknown username is a 404 about the form, not a sign the org is gone.
      throw isStatus(error, 404) && error.detail === "no such user"
        ? new Error(errorMessage(error))
        : error;
    }
    form?.reset();
    await props.onSent();
  });
  return (
    <form
      ref={(element) => {
        form = element;
      }}
      class={styles.inline}
      onSubmit={(event) => {
        const value = formValues(event);
        void send.start(value("username").trim(), value("role") === "owner" ? "owner" : "member");
      }}
    >
      <Field label="Username" name="username" maxLength={64} placeholder="ada" />
      <Select label="Role" name="role" value="member" options={ROLE_OPTIONS} />
      <Button type="submit" variant="primary" aria-disabled={aria(send.busy())}>
        Invite
      </Button>
      <FormError error={send.error()} />
    </form>
  );
}

function Invitations() {
  const view = useOrg();
  const invitations = useLoad(() => fetchInvitations(view.org().id));
  return (
    <Section title="Invitations">
      <p class={styles.muted}>
        Invite people by their Microscope username. They join once they accept, from Organizations
        in their account menu. An invitation lasts a week.
      </p>
      <InviteForm onSent={invitations.reload} />
      <Loaded load={invitations} what="invitations">
        {(found) => <Pending invitations={found} onChanged={invitations.reload} />}
      </Loaded>
    </Section>
  );
}

/** /app/orgs/:id: who is in the org and their roles, and for owners, who is invited. */
export function OrgMembers() {
  const view = useOrg();
  const members = useLoad(() => fetchMembers(view.org().id));
  return (
    <>
      <Section title="Members">
        <Loaded load={members} what="members">
          {(found) => (
            <>
              <p class={styles.muted}>
                {count(found().length, "member")}.{" "}
                {view.owner()
                  ? "Owners can do everything; members get the base permission and their teams' access."
                  : "Only owners can invite people or change roles."}
              </p>
              <MemberList members={found} onChanged={members.reload} />
            </>
          )}
        </Loaded>
      </Section>
      <Show when={view.owner()}>
        <Invitations />
      </Show>
    </>
  );
}
