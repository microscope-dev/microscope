import { useNavigate } from "@solidjs/router";
import { createSignal, Show } from "solid-js";

import { Field, FormError, formValues } from "../auth/forms";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { deleteOrg, type Permission, PERMISSION_LABEL, PERMISSIONS, updateOrg } from "./api";
import { OrgFrame, Section, Select, useOrg, useOrgAction } from "./Frame";

import styles from "./orgs.module.css";

const BASE_OPTIONS = PERMISSIONS.map((value) => ({ value, label: PERMISSION_LABEL[value] }));

function SettingsBody() {
  const view = useOrg();
  const navigate = useNavigate();
  const [asking, setAsking] = createSignal(false);
  const rename = useOrgAction(async (name: string) => {
    await updateOrg(view.org().id, { name });
    await view.reload();
  });
  const base = useOrgAction(async (to: Permission) => {
    await updateOrg(view.org().id, { base_permission: to });
    await view.reload();
  });
  const remove = useOrgAction(async () => {
    await deleteOrg(view.org().id);
    navigate("/app/orgs", { replace: true });
  });

  return (
    <>
      <Section title="Organization name">
        <Show
          when={view.owner()}
          fallback={<p class={styles.muted}>Only owners can rename the organization.</p>}
        >
          <form
            class={styles.inline}
            onSubmit={(event) => {
              const value = formValues(event);
              void rename.start(value("name"));
            }}
          >
            <Field label="Name" name="name" value={view.org().name} maxLength={64} />
            <Button type="submit" variant="primary" aria-disabled={aria(rename.busy())}>
              Rename
            </Button>
            <FormError error={rename.error()} />
          </form>
        </Show>
      </Section>
      <Section title="Base permission">
        <p class={styles.muted}>
          What every member can do in every project before team grants. Teams can only add to it.
          Owners can always do everything.
        </p>
        <Select
          label="Base permission"
          value={view.org().base_permission}
          options={BASE_OPTIONS}
          disabled={!view.owner() || base.busy()}
          onChange={(to) => void base.start(to)}
        />
        <FormError error={base.error()} />
      </Section>
      <Show when={view.owner()}>
        <Section title="Delete organization">
          <p class={styles.muted}>
            Deleting removes its projects, teams, members, and recorded data. It cannot be undone.
          </p>
          <div class={styles.actions}>
            <Button variant="danger" onClick={() => setAsking(true)}>
              Delete organization
            </Button>
          </div>
          <Dialog
            open={asking()}
            onClose={() => setAsking(false)}
            title={`Delete ${view.org().name}?`}
          >
            <p class={styles.muted}>Everything in it goes too.</p>
            <FormError error={remove.error()} />
            <div class={styles.actions}>
              <Button
                variant="danger"
                aria-disabled={aria(remove.busy())}
                onClick={() => void remove.start()}
              >
                Delete for good
              </Button>
              <Button onClick={() => setAsking(false)}>Keep it</Button>
            </div>
          </Dialog>
        </Section>
      </Show>
    </>
  );
}

/** /app/orgs/:id/settings: the org's name, base permission, and deletion. */
export function SettingsPage(props: { id: number }) {
  return (
    <OrgFrame id={props.id} section="settings">
      <SettingsBody />
    </OrgFrame>
  );
}
