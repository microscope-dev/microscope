import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createEffect, createSignal, For, Loading, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues, useAction } from "../auth/forms";
import { SignedIn } from "../auth/SignedIn";
import { usePageCommands } from "../shell/chrome";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import {
  DetailHeader,
  isUnder,
  MasterDetail,
  NavEmpty,
  NavGroup,
  NavLink,
} from "../ui/MasterDetail";
import { Section } from "../ui/Section";
import { EmptyState, LoadingState } from "../ui/States";
import { toast } from "../ui/Toast";
import { createOrg, fetchMyInvitations, fetchOrgs, type Org, ROLE_LABEL } from "./api";
import { CatalogContext, type OrgsCatalog, useOrgsCatalog } from "./context";

import styles from "../ui/page.module.css";

export const INVITATIONS = "/app/orgs/invitations";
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

/**
 * /app/orgs: every org you are in down the left, the open one on the right, and invitations
 * waiting for an answer at the top of the list.
 */
export function OrgsShell(props: { children?: JSX.Element }) {
  return (
    <SignedIn>
      <Shell>{props.children}</Shell>
    </SignedIn>
  );
}

function Shell(props: { children?: JSX.Element }) {
  const location = useLocation();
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
            <MasterDetail
              title="Organizations"
              navLabel="Organizations"
              nav={
                <>
                  <Show when={data().invitations.length > 0}>
                    <NavGroup>
                      <NavLink
                        href={INVITATIONS}
                        current={location.pathname === INVITATIONS}
                        count={data().invitations.length}
                      >
                        Invitations
                      </NavLink>
                    </NavGroup>
                  </Show>
                  <NavGroup label="Your organizations">
                    <Show when={data().orgs.length > 0} fallback={<NavEmpty>None yet</NavEmpty>}>
                      <For each={data().orgs}>
                        {(org) => (
                          <NavLink
                            href={orgHref(org.id)}
                            current={isUnder(location.pathname, orgHref(org.id))}
                            meta={ROLE_LABEL[org.role]}
                          >
                            {org.name}
                          </NavLink>
                        )}
                      </For>
                    </Show>
                  </NavGroup>
                </>
              }
              footer={<Button onClick={catalog.openCreate}>+ New organization</Button>}
            >
              <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
            </MasterDetail>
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

/**
 * /app/orgs itself. Invitations come first because they wait on an answer, then the first org.
 * With neither, it explains what an organization is for.
 */
export function OrgsLanding() {
  const catalog = useOrgsCatalog();
  const navigate = useNavigate();
  createEffect(
    () => ({ invitations: catalog.invitations().length, first: catalog.orgs()[0] }),
    ({ invitations, first }) => {
      if (invitations > 0) {
        navigate(INVITATIONS, { replace: true });
      } else if (first) {
        navigate(orgHref(first.id), { replace: true });
      }
    },
  );
  return (
    <Show when={catalog.orgs().length === 0 && catalog.invitations().length === 0}>
      <DetailHeader title="Organizations" />
      <Section title="Get started">
        <EmptyState title="You are not in any organization">
          An organization shares projects, machines, and recorded data with your team. Make one, or
          ask an owner to invite you by your username.
        </EmptyState>
        <div>
          <Button variant="primary" onClick={() => catalog.openCreate()}>
            Create an organization
          </Button>
        </div>
      </Section>
    </Show>
  );
}
