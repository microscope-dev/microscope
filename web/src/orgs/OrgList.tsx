import { useNavigate } from "@solidjs/router";
import { For, Show } from "solid-js";

import { FormError, useAction } from "../auth/forms";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Page } from "../ui/PageFrame";
import { Section } from "../ui/Section";
import { EmptyState } from "../ui/States";
import { toast } from "../ui/Toast";
import { acceptInvitation, declineInvitation, type MyInvitation, ROLE_LABEL } from "./api";
import { useOrgsCatalog } from "./context";
import { orgHref } from "./OrgsShell";

import styles from "../ui/page.module.css";

/** /app/orgs: the orgs that asked you to join, since those wait on an answer, then your own. */
export function OrgList() {
  const catalog = useOrgsCatalog();
  return (
    <Page
      title="Organizations"
      width="form"
      actions={
        <Button variant="primary" onClick={() => catalog.openCreate()}>
          + New organization
        </Button>
      }
    >
      <Show when={catalog.invitations().length > 0}>
        <Invitations />
      </Show>
      <Section title="Your organizations">
        <Show
          when={catalog.orgs().length > 0}
          fallback={
            <EmptyState title="You are not in any organization">
              An organization shares projects, machines, and recorded data with your team. Make one,
              or ask an owner to invite you by your username.
            </EmptyState>
          }
        >
          <ul class={styles.list} aria-label="Organizations">
            <For each={catalog.orgs()} keyed={(org) => org.id}>
              {(org) => (
                <li class={styles.row}>
                  <a class={styles.grow} href={orgHref(org().id)}>
                    {org().name}
                  </a>
                  <span class={styles.muted}>{ROLE_LABEL[org().role]}</span>
                </li>
              )}
            </For>
          </ul>
        </Show>
      </Section>
    </Page>
  );
}

function Invitations() {
  const catalog = useOrgsCatalog();
  const navigate = useNavigate();
  const accept = useAction(async (each: MyInvitation) => {
    const org = await acceptInvitation(each.org.id);
    await catalog.reload();
    toast({ message: `You joined ${org.name}.`, tone: "ok" });
    navigate(orgHref(org.id));
  });
  const decline = useAction(async (each: MyInvitation) => {
    await declineInvitation(each.org.id);
    await catalog.reload();
  });
  // One answer per invitation: never join and decline at once.
  const busy = () => accept.busy() || decline.busy();

  return (
    <Section title="Invitations">
      <p class={styles.muted}>
        Joining gives you access to the organization's projects. An invitation lasts a week.
      </p>
      <ul class={styles.list} aria-label="Invitations">
        <For each={catalog.invitations()} keyed={(each) => each.org.id}>
          {(each) => (
            <li class={styles.row}>
              <span class={styles.grow}>
                <strong>{each().org.name}</strong>
                <span class={styles.muted}>
                  As {ROLE_LABEL[each().role].toLowerCase()}
                  {each().invited_by === null ? "" : `, invited by ${each().invited_by}`}
                </span>
              </span>
              <div class={styles.actions}>
                <Button
                  variant="primary"
                  aria-label={`Join ${each().org.name}`}
                  aria-disabled={aria(busy())}
                  onClick={() => {
                    if (!busy()) {
                      void accept.start(each());
                    }
                  }}
                >
                  Join
                </Button>
                <Button
                  aria-label={`Decline ${each().org.name}`}
                  aria-disabled={aria(busy())}
                  onClick={() => {
                    if (!busy()) {
                      void decline.start(each());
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
  );
}
