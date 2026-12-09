import { useNavigate } from "@solidjs/router";
import { createSignal, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues } from "../auth/forms";
import { ConfirmDialog, SavedBadge, useSavedFlash } from "../data/parts";
import { useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
import { toast } from "../ui/Toast";
import {
  deleteOrg,
  fetchMembers,
  type Member,
  type Permission,
  PERMISSION_LABEL,
  PERMISSIONS,
  removeMember,
  updateOrg,
} from "./api";
import { useOrg, useOrgAction } from "./context";

import styles from "../ui/page.module.css";

const BASE_OPTIONS = PERMISSIONS.map((value) => ({ value, label: PERMISSION_LABEL[value] }));

function General() {
  const view = useOrg();
  const saved = useSavedFlash();
  const rename = useOrgAction(async (name: string) => {
    saved.clear();
    await updateOrg(view.org().id, { name });
    await view.reload();
    saved.flash(true);
  });
  return (
    <Section title="General">
      <Show
        when={view.owner()}
        fallback={<p class={styles.muted}>Only owners can rename the organization.</p>}
      >
        <form
          class={styles.formStack}
          onSubmit={(event) => {
            const value = formValues(event);
            void rename.start(value("name"));
          }}
        >
          <div class={styles.inline}>
            {/* The name as the page opened, so a reload does not wipe what is typed. */}
            <Field
              label="Organization name"
              name="name"
              value={untrack(() => view.org().name)}
              maxLength={64}
            />
            <Button type="submit" variant="primary" aria-disabled={aria(rename.busy())}>
              Save
            </Button>
            <SavedBadge show={saved.saved() !== null} />
          </div>
          <FormError error={rename.error()} />
        </form>
      </Show>
    </Section>
  );
}

function BasePermission() {
  const view = useOrg();
  const saved = useSavedFlash();
  const change = useOrgAction(async (to: Permission) => {
    saved.clear();
    await updateOrg(view.org().id, { base_permission: to });
    await view.reload();
    saved.flash(true);
  });
  return (
    <Section title="Base permission">
      <p class={styles.muted}>
        What every member can do in every project before team grants. Teams can only add to it.
        Owners can always do everything.
      </p>
      <span class={styles.cellInline}>
        <Select
          label="Base permission"
          value={view.org().base_permission}
          options={BASE_OPTIONS}
          disabled={!view.owner() || change.busy()}
          onChange={(to) => void change.start(to)}
        />
        <SavedBadge show={saved.saved() !== null} />
      </span>
      <FormError error={change.error()} />
    </Section>
  );
}

function Leave(props: { me: Member; lastOwner: boolean }) {
  const view = useOrg();
  const navigate = useNavigate();
  const [asking, setAsking] = createSignal(false);
  const leave = useOrgAction(async () => {
    const name = view.org().name;
    await removeMember(view.org().id, props.me.id);
    setAsking(false);
    await view.reload();
    toast({ message: `You left ${name}.`, tone: "ok" });
    navigate("/app/orgs", { replace: true });
  });
  return (
    <Section title="Leave organization">
      <Show
        when={!props.lastOwner}
        fallback={
          <p class={styles.muted}>
            You are the only owner. Make someone else an owner first, or delete the organization.
          </p>
        }
      >
        <p class={styles.muted}>You lose access to its projects. An owner can invite you back.</p>
        <div class={styles.actions}>
          <Button variant="danger" onClick={() => setAsking(true)}>
            Leave organization
          </Button>
        </div>
        <ConfirmDialog
          open={asking()}
          title={`Leave ${view.org().name}?`}
          body="You lose access to its projects right away."
          confirmLabel="Leave"
          busy={leave.busy()}
          error={leave.error()}
          onConfirm={() => void leave.start()}
          onClose={() => setAsking(false)}
        />
      </Show>
    </Section>
  );
}

/** Deleting takes every project and recording with it, so it asks for the name typed out. */
function Delete() {
  const view = useOrg();
  const navigate = useNavigate();
  const [asking, setAsking] = createSignal(false);
  const [typed, setTyped] = createSignal("");
  const matches = () => typed().trim() === view.org().name;
  const remove = useOrgAction(async () => {
    const name = view.org().name;
    await deleteOrg(view.org().id);
    setAsking(false);
    await view.reload();
    toast({ message: `Deleted ${name}.`, tone: "ok" });
    navigate("/app/orgs", { replace: true });
  });
  const close = () => {
    setAsking(false);
    setTyped("");
  };
  return (
    <Section title="Delete organization">
      <p class={styles.muted}>
        Deleting removes its projects, teams, members, and recorded data. It cannot be undone.
      </p>
      <div class={styles.actions}>
        <Button variant="danger" onClick={() => setAsking(true)}>
          Delete organization
        </Button>
      </div>
      <Dialog open={asking()} onClose={close} title={`Delete ${view.org().name}?`}>
        <form
          class={styles.formStack}
          onSubmit={(event) => {
            event.preventDefault();
            if (matches()) {
              void remove.start();
            }
          }}
        >
          <p class={styles.muted}>Everything in it goes too. This cannot be undone.</p>
          <Field
            label={`Type ${view.org().name} to confirm`}
            name="confirm"
            onInput={setTyped}
            autofocus
          />
          <FormError error={remove.error()} />
          <div class={styles.actions}>
            <Button
              type="submit"
              variant="danger"
              aria-disabled={aria(remove.busy() || !matches())}
            >
              Delete for good
            </Button>
            <Button onClick={close}>Keep it</Button>
          </div>
        </form>
      </Dialog>
    </Section>
  );
}

/** /app/orgs/:id/settings: the name, base permission, leaving, and deleting. */
export function OrgSettings() {
  const view = useOrg();
  const session = useSession();
  const members = useLoad(() => fetchMembers(view.org().id));
  return (
    <>
      <General />
      <BasePermission />
      <Loaded load={members} what="members">
        {(found) => {
          const me = () => found().find((each) => each.username === session.account()?.username);
          const owners = () => found().filter((each) => each.role === "owner").length;
          return (
            <Show when={me()}>
              {(mine) => <Leave me={mine()} lastOwner={view.owner() && owners() <= 1} />}
            </Show>
          );
        }}
      </Loaded>
      <Show when={view.owner()}>
        <Delete />
      </Show>
    </>
  );
}
