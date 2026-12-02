import { useNavigate } from "@solidjs/router";
import { createSignal } from "solid-js";

import { sendJson } from "../api";
import { FormError, useAction } from "../auth/forms";
import { type Session, useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { AccountFrame, Section } from "./Frame";

import styles from "./account.module.css";

/** Ends every browser session and revokes every CLI token, this browser's included. */
async function signOutEverywhere(session: Session): Promise<void> {
  await sendJson("POST", "/api/logout/everywhere");
  await session.refresh();
}

/** /app/account: who is signed in, and signing out everywhere. */
export function Overview() {
  const session = useSession();
  const navigate = useNavigate();
  const [asking, setAsking] = createSignal(false);
  const everywhere = useAction(async () => {
    await signOutEverywhere(session);
    navigate("/app/login", { replace: true });
  });

  return (
    <AccountFrame title="Account">
      <Section title="Profile">
        <dl class={styles.list}>
          <div class={styles.row}>
            <dt class={styles.muted}>Username</dt>
            <dd>{session.account()?.username}</dd>
          </div>
          <div class={styles.row}>
            <dt class={styles.muted}>Email</dt>
            <dd>{session.account()?.email}</dd>
          </div>
        </dl>
      </Section>
      <Section title="Sessions">
        <p class={styles.muted}>
          Signing out everywhere ends every browser session and revokes every CLI token, including
          this one.
        </p>
        <div class={styles.actions}>
          <Button variant="danger" onClick={() => setAsking(true)}>
            Sign out everywhere
          </Button>
        </div>
      </Section>
      <Dialog open={asking()} onClose={() => setAsking(false)} title="Sign out everywhere?">
        <p class={styles.muted}>Every browser and terminal will need to sign in again.</p>
        <FormError error={everywhere.error()} />
        <div class={styles.actions}>
          <Button
            variant="danger"
            aria-disabled={aria(everywhere.busy())}
            onClick={() => void everywhere.start()}
          >
            Sign out everywhere
          </Button>
          <Button onClick={() => setAsking(false)} data-autofocus>
            Cancel
          </Button>
        </div>
      </Dialog>
    </AccountFrame>
  );
}
