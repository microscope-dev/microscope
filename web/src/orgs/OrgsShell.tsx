import { useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createSignal, Loading } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues, useAction } from "../auth/forms";
import { SignedIn } from "../auth/SignedIn";
import { usePageCommands } from "../shell/pageCommands";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { LoadingState } from "../ui/States";
import { toast } from "../ui/Toast";
import { createOrg, fetchMyInvitations, fetchOrgs, type Org } from "./api";
import { CatalogContext, type OrgsCatalog } from "./context";

import styles from "../ui/page.module.css";

export const orgHref = (id: number) => `/app/orgs/${id}`;

function CreateOrgDialog(props: {
  open: boolean;
  onClose: () => void;
  onCreated: (org: Org) => void;
}) {
  let form: HTMLFormElement | undefined;
  const create = useAction(async (name: string) => {
    const made = await createOrg(name);
    form?.reset();
    props.onCreated(made);
  });
  return (
    <Dialog open={props.open} onClose={props.onClose} title="New organization">
      <form
        ref={(element) => {
          form = element;
        }}
        class={styles.formStack}
        onSubmit={(event) => {
          const value = formValues(event);
          void create.start(value("name"));
        }}
      >
        <Field
          label="Organization name"
          name="name"
          maxLength={64}
          placeholder="Acme"
          hint="You will be its owner, and can invite people once it exists."
          autofocus
        />
        <FormError error={create.error()} />
        <div class={styles.actions}>
          <Button type="submit" variant="primary" aria-disabled={aria(create.busy())}>
            Create organization
          </Button>
          <Button onClick={() => props.onClose()}>Cancel</Button>
        </div>
      </form>
    </Dialog>
  );
}

/** Every /app/orgs page: your orgs and invitations, loaded once and shared between them. */
export function OrgsShell(props: { children?: JSX.Element }) {
  return (
    <SignedIn>
      <Shell>{props.children}</Shell>
    </SignedIn>
  );
}

function Shell(props: { children?: JSX.Element }) {
  const navigate = useNavigate();
  const [creating, setCreating] = createSignal(false);
  const load = useLoad(async () => {
    const [orgs, invitations] = await Promise.all([fetchOrgs(), fetchMyInvitations()]);
    return { orgs, invitations };
  });

  return (
    <Loaded load={load} what="your organizations">
      {(data) => {
        const catalog: OrgsCatalog = {
          orgs: () => data().orgs,
          invitations: () => data().invitations,
          reload: load.reload,
          openCreate: () => setCreating(true),
        };
        usePageCommands(() => [
          {
            id: "org.new",
            title: "New organization…",
            group: "Organization",
            keywords: "create team workspace",
            run: catalog.openCreate,
          },
        ]);
        return (
          <CatalogContext value={catalog}>
            <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
            <CreateOrgDialog
              open={creating()}
              onClose={() => setCreating(false)}
              onCreated={(made) => {
                setCreating(false);
                toast({ message: `Created ${made.name}. Invite your team next.`, tone: "ok" });
                void load.reload().then(() => navigate(orgHref(made.id)));
              }}
            />
          </CatalogContext>
        );
      }}
    </Loaded>
  );
}
