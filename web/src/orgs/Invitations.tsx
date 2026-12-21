import { useNavigate } from "@solidjs/router";
import { For, Show } from "solid-js";

import { FormError, useAction } from "../auth/forms";
import { useBreadcrumbs } from "../shell/chrome";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { DetailHeader } from "../ui/MasterDetail";
import { Section } from "../ui/Section";
import { EmptyState } from "../ui/States";
import { toast } from "../ui/Toast";
import { acceptInvitation, declineInvitation, type MyInvitation, ROLE_LABEL } from "./api";
import { useOrgsCatalog } from "./context";
import { orgHref } from "./OrgsShell";

import styles from "../ui/page.module.css";

/** /app/orgs/invitations: orgs that asked you to join, each waiting for a yes or a no. */
export function InvitationsPage() {
  useBreadcrumbs(() => ({
    parents: [{ label: "Organizations", href: "/app/orgs" }],
    current: "Invitations",
  }));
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
    if (catalog.invitations().length === 0) {
      navigate("/app/orgs", { replace: true });
    }
  });
  // One answer per invitation: never join and decline at once.
  const busy = () => accept.busy() || decline.busy();

  return (
    <>
      <DetailHeader title="Invitations" />
      <Section title="Waiting for you">
        <Show
          when={catalog.invitations().length > 0}
          fallback={<EmptyState title="No invitations are waiting" />}
        >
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
        </Show>
        <FormError error={accept.error() ?? decline.error()} />
      </Section>
    </>
  );
}
