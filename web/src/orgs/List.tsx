import { useNavigate } from "@solidjs/router";
import { For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues, useAction } from "../auth/forms";
import { AppPage } from "../pages/Placeholder";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
import {
  acceptInvitation,
  createOrg,
  declineInvitation,
  fetchMyInvitations,
  fetchOrgs,
  type MyInvitation,
  type Org,
  ROLE_LABEL,
} from "./api";
import { orgHref, Section, SignedIn } from "./Frame";

import styles from "./orgs.module.css";

function Invitations(props: { invitations: () => MyInvitation[]; onChanged: () => Promise<void> }) {
  const navigate = useNavigate();
  const accept = useAction(async (id: number) => {
    const org = await acceptInvitation(id);
    navigate(orgHref(org.id));
  });
  const decline = useAction(async (id: number) => {
    await declineInvitation(id);
    await props.onChanged();
  });
  const busy = () => accept.busy() || decline.busy();
  return (
    <Show when={props.invitations().length > 0}>
      <Section title="Invitations">
        <ul class={styles.list} aria-label="Invitations">
          <For each={props.invitations()}>
            {(each) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>{each.org.name}</span>
                  <span class={styles.muted}>
                    As {ROLE_LABEL[each.role].toLowerCase()}
                    {each.invited_by === null ? "" : `, from ${each.invited_by}`}
                  </span>
                </span>
                <div class={styles.actions}>
                  <Button
                    variant="primary"
                    aria-label={`Join ${each.org.name}`}
                    aria-disabled={aria(busy())}
                    onClick={() => {
                      // One answer per invitation: never join and decline at once.
                      if (!busy()) {
                        void accept.start(each.org.id);
                      }
                    }}
                  >
                    Join
                  </Button>
                  <Button
                    aria-label={`Decline ${each.org.name}`}
                    aria-disabled={aria(busy())}
                    onClick={() => {
                      if (!busy()) {
                        void decline.start(each.org.id);
                      }
                    }}
                  >
                    Decline
                  </Button>
                </div>
              </li>
            )}
          </For>
        </ul>
        <FormError error={accept.error() ?? decline.error()} />
      </Section>
    </Show>
  );
}

function OrgList(props: { orgs: () => Org[] }) {
  return (
    <Show
      when={props.orgs().length > 0}
      fallback={
        <EmptyState title="You are not in any organization">
          Make one below, or ask an owner to invite you.
        </EmptyState>
      }
    >
      <ul class={styles.list} aria-label="Your organizations">
        <For each={props.orgs()}>
          {(org) => (
            <li class={styles.row}>
              <span class={styles.grow}>
                <a href={orgHref(org.id)}>{org.name}</a>
              </span>
              <span class={styles.muted}>{ROLE_LABEL[org.role]}</span>
            </li>
          )}
        </For>
      </ul>
    </Show>
  );
}

function CreateOrg() {
  const navigate = useNavigate();
  const create = useAction(async (name: string) => {
    const org = await createOrg(name);
    navigate(orgHref(org.id));
  });
  return (
    <form
      class={styles.inline}
      onSubmit={(event) => {
        const value = formValues(event);
        void create.start(value("name"));
      }}
    >
      <Field label="Name" name="name" maxLength={64} />
      <Button type="submit" variant="primary" aria-disabled={aria(create.busy())}>
        Create organization
      </Button>
      <FormError error={create.error()} />
    </form>
  );
}

/** /app/orgs: your organizations, invitations waiting for you, and making a new one. */
export function OrgsPage() {
  return (
    <AppPage title="Organizations">
      <SignedIn>
        <OrgsBody />
      </SignedIn>
    </AppPage>
  );
}

function OrgsBody() {
  const orgs = useLoad(fetchOrgs);
  const invitations = useLoad(fetchMyInvitations);
  return (
    <>
      <Loaded load={invitations} what="your invitations">
        {(found) => <Invitations invitations={found} onChanged={invitations.reload} />}
      </Loaded>
      <Section title="Your organizations">
        <Loaded load={orgs} what="your organizations">
          {(found) => <OrgList orgs={found} />}
        </Loaded>
      </Section>
      <Section title="New organization">
        <p class={styles.muted}>You will be its owner, and can invite people once it exists.</p>
        <CreateOrg />
      </Section>
    </>
  );
}
