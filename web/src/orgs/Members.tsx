import { useNavigate } from "@solidjs/router";
import { For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues } from "../auth/forms";
import { useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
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
import { OrgFrame, Section, Select, useOrg, useOrgAction } from "./Frame";

import styles from "./orgs.module.css";

const ROLE_OPTIONS = ROLES.map((value) => ({ value, label: ROLE_LABEL[value] }));

function MemberList(props: { members: () => Member[]; onChanged: () => Promise<void> }) {
  const view = useOrg();
  const session = useSession();
  const navigate = useNavigate();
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
    if (member.username === session.account()?.username) {
      navigate("/app/orgs");
      return;
    }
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
                  <Show when={!view.owner()}>
                    <span class={styles.muted}>{ROLE_LABEL[member().role]}</span>
                  </Show>
                  <Show when={view.owner() && lastOwner(member())}>
                    <span class={styles.muted}>The only owner</span>
                  </Show>
                </span>
                <Show when={view.owner()}>
                  <Select
                    label={`Role for ${member().username}`}
                    hideLabel
                    value={member().role}
                    options={ROLE_OPTIONS}
                    disabled={busy() || lastOwner(member())}
                    onChange={(to) => void change.start(member(), to)}
                  />
                </Show>
                <Show when={(view.owner() || me()) && !lastOwner(member())}>
                  <Button
                    variant="danger"
                    aria-label={me() ? "Leave organization" : `Remove ${member().username}`}
                    aria-disabled={aria(busy())}
                    onClick={() => {
                      // Never remove someone while their role is still changing.
                      if (!busy()) {
                        void remove.start(member());
                      }
                    }}
                  >
                    {me() ? "Leave" : "Remove"}
                  </Button>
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
                  <span class={styles.muted}>As {ROLE_LABEL[each.role].toLowerCase()}</span>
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
  const send = useOrgAction(async (username: string, as: Role) => {
    await invite(view.org().id, username, as);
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
      <Field label="Username" name="username" maxLength={64} />
      <Select label="Role" name="role" value="member" options={ROLE_OPTIONS} />
      <Button type="submit" variant="primary" aria-disabled={aria(send.busy())}>
        Invite
      </Button>
      <FormError error={send.error()} />
    </form>
  );
}

function OwnerInvitations() {
  const view = useOrg();
  const invitations = useLoad(() => fetchInvitations(view.org().id));
  return (
    <Section title="Invitations">
      <p class={styles.muted}>
        Invite someone by their Microscope username. They join once they accept from their
        Organizations page; an invitation lasts a week.
      </p>
      <InviteForm onSent={invitations.reload} />
      <Loaded load={invitations} what="invitations">
        {(found) => <Pending invitations={found} onChanged={invitations.reload} />}
      </Loaded>
    </Section>
  );
}

function MembersBody() {
  const view = useOrg();
  const members = useLoad(() => fetchMembers(view.org().id));
  return (
    <>
      <Section title="Members">
        <Show when={!view.owner()}>
          <p class={styles.muted}>Only owners can invite people or change roles.</p>
        </Show>
        <Loaded load={members} what="members">
          {(found) => (
            <Show when={found().length > 0} fallback={<EmptyState title="No members" />}>
              <MemberList members={found} onChanged={members.reload} />
            </Show>
          )}
        </Loaded>
      </Section>
      <Show when={view.owner()}>
        <OwnerInvitations />
      </Show>
    </>
  );
}

/** /app/orgs/:id: who is in the org, their roles, and invitations. */
export function MembersPage(props: { id: number }) {
  return (
    <OrgFrame id={props.id} section="members">
      <MembersBody />
    </OrgFrame>
  );
}
