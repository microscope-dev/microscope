import { useNavigate } from "@solidjs/router";
import { createSignal, For, Show } from "solid-js";

import { sendJson } from "../api";
import { FormError, useAction } from "../auth/forms";
import { signOut, useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { type BrowserSession, day, fetchSessions, revokeSession } from "./api";
import { AccountFrame, Loaded, Section, useLoad } from "./Frame";

import styles from "./account.module.css";

function SessionList(props: { sessions: () => BrowserSession[]; onChanged: () => Promise<void> }) {
  const revoke = useAction(async (id: number) => {
    await revokeSession(id);
    await props.onChanged();
  });

  return (
    <>
      <ul class={styles.list} aria-label="Active sessions">
        <For each={props.sessions()}>
          {(each) => (
            <li class={styles.row}>
              <span class={styles.grow}>
                <span class={styles.inline}>
                  <span>{each.current ? "This browser" : "Browser session"}</span>
                  <Show when={each.current}>
                    <span class={[styles.badge, styles.badgeAccent].join(" ")}>Current</span>
                  </Show>
                </span>
                <span class={styles.muted}>
                  Signed in {day(each.createdAt * 1000)}, expires {day(each.expiresAt * 1000)}
                </span>
              </span>
              <Show when={!each.current}>
                <Button
                  variant="danger"
                  aria-label={`Sign out session from ${day(each.createdAt * 1000)}`}
                  aria-disabled={aria(revoke.busy())}
                  onClick={() => void revoke.start(each.id)}
                >
                  Revoke
                </Button>
              </Show>
            </li>
          )}
        </For>
      </ul>
      <FormError error={revoke.error()} />
    </>
  );
}

function OverviewBody() {
  const session = useSession();
  const navigate = useNavigate();
  const [asking, setAsking] = createSignal(false);
  const sessions = useLoad(fetchSessions);
  const out = useAction(async () => {
    await signOut();
    navigate("/app/login", { replace: true });
    session.signedOut();
  });
  // Ends every browser session and revokes every CLI token, this browser's included.
  const everywhere = useAction(async () => {
    await sendJson("POST", "/api/logout/everywhere");
    navigate("/app/login", { replace: true });
    session.signedOut();
  });
  const account = () => session.account();

  return (
    <>
      <Section title="Profile">
        <dl class={styles.facts}>
          <div class={styles.fact}>
            <dt>Username</dt>
            <dd>{account()?.username}</dd>
          </div>
          <div class={styles.fact}>
            <dt>Email</dt>
            <dd class={styles.inline}>
              <span>{account()?.email}</span>
              <span
                class={[
                  styles.badge,
                  account()?.emailConfirmed ? styles.badgeOk : styles.badgeWarn,
                ].join(" ")}
              >
                {account()?.emailConfirmed ? "Verified" : "Unverified"}
              </span>
            </dd>
          </div>
          <Show when={account()?.createdAt}>
            {(createdAt) => (
              <div class={styles.fact}>
                <dt>Member since</dt>
                <dd>{day(createdAt() * 1000)}</dd>
              </div>
            )}
          </Show>
        </dl>
      </Section>
      <Section title="Active sessions">
        <Loaded load={sessions} what="your active sessions">
          {(found) => <SessionList sessions={found} onChanged={sessions.reload} />}
        </Loaded>
        <FormError error={out.error()} />
        <div class={styles.footer}>
          <Button aria-disabled={aria(out.busy())} onClick={() => void out.start()}>
            Sign out
          </Button>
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
    </>
  );
}

/** /app/account: who is signed in, active sessions, and signing out. */
export function Overview() {
  return (
    <AccountFrame title="Account">
      <OverviewBody />
    </AccountFrame>
  );
}
