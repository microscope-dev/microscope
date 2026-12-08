import { createSignal, Show } from "solid-js";

import { useSession } from "../shell/account";
import { SignOutDialog } from "../shell/SignOutDialog";
import { Button } from "../ui/Button";
import { day } from "./api";
import { Section } from "./Frame";
import { PreferenceSections } from "./Preferences";

import styles from "./account.module.css";

function GeneralBody() {
  const session = useSession();
  const [signingOut, setSigningOut] = createSignal(false);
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
        <div class={styles.footer}>
          <Button onClick={() => setSigningOut(true)}>Sign out</Button>
        </div>
      </Section>
      <PreferenceSections />
      <SignOutDialog
        open={signingOut()}
        onClose={() => setSigningOut(false)}
        onSignedOut={session.signedOut}
      />
    </>
  );
}

/** /app/account: profile, sign out, and browser preferences. */
export function Overview() {
  return <GeneralBody />;
}
