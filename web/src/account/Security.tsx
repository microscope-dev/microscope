import { For, Show } from "solid-js";

import { FormError, useAction } from "../auth/forms";
import { useFeatures } from "../auth/Login";
import { passkeysSupported, addPasskey, deviceName } from "../auth/passkeys";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
import { day, fetchMethods, fetchTotpEnabled, type Methods, removePasskey, waysIn } from "./api";
import { Loaded, Section, useLoad } from "./Frame";
import { LAST_WAY, SignInMethods } from "./Identities";
import { Sessions } from "./Sessions";
import { TotpSection } from "./Totp";
import { asVerified, VerifyDialog } from "./Verify";

import styles from "./account.module.css";

function Passkeys(props: { methods: () => Methods; onChanged: () => Promise<void> }) {
  const add = useAction(async () => {
    await asVerified(() => addPasskey(deviceName()));
    await props.onChanged();
  });
  const remove = useAction(async (id: number) => {
    await asVerified(() => removePasskey(id));
    await props.onChanged();
  });
  const last = () => waysIn(props.methods()) <= 1;

  return (
    <>
      <p class={styles.muted}>
        A passkey signs you in with this device's screen lock or a security key, without a password.
      </p>
      <Show
        when={props.methods().passkeys.length > 0}
        fallback={<EmptyState title="No passkeys yet" />}
      >
        <ul class={styles.list} aria-label="Passkeys">
          <For each={props.methods().passkeys}>
            {(passkey) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>{passkey.name}</span>
                  <span class={styles.muted}>
                    Added {day(passkey.createdAt * 1000)}
                    {passkey.lastUsedAt === null
                      ? ", never used"
                      : `, last used ${day((passkey.lastUsedAt ?? 0) * 1000)}`}
                  </span>
                </span>
                <Button
                  variant="danger"
                  aria-label={`Remove passkey ${passkey.name}`}
                  aria-disabled={aria(remove.busy() || last())}
                  title={last() ? LAST_WAY : undefined}
                  onClick={() => {
                    if (!last()) {
                      void remove.start(passkey.id);
                    }
                  }}
                >
                  Remove
                </Button>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <FormError error={add.error() ?? remove.error()} />
      <div class={styles.actions}>
        <Button aria-disabled={aria(add.busy())} onClick={() => void add.start()}>
          Add a passkey
        </Button>
      </div>
    </>
  );
}

/** The page itself, made only once someone is signed in, so it never asks while signed out. */
function SecurityBody() {
  const features = useFeatures();
  const methods = useLoad(fetchMethods);

  return (
    <>
      <Section title="Sign-in methods">
        <Loaded load={methods} what="your sign-in methods">
          {(found) => (
            <SignInMethods methods={found} features={features} onChanged={methods.reload} />
          )}
        </Loaded>
      </Section>
      <Sessions />
      <Show when={features.passkeys && passkeysSupported()}>
        <Section title="Passkeys">
          <Loaded load={methods} what="your passkeys">
            {(found) => <Passkeys methods={found} onChanged={methods.reload} />}
          </Loaded>
        </Section>
      </Show>
      <Show when={features.totp}>
        <Totp />
      </Show>
      <VerifyDialog />
    </>
  );
}

function Totp() {
  const totp = useLoad(fetchTotpEnabled);
  return (
    <Section title="Two-factor authentication">
      <Loaded load={totp} what="two-factor settings">
        {(enabled) => <TotpSection enabled={enabled()} onChanged={totp.reload} />}
      </Loaded>
    </Section>
  );
}

/**
 * /app/account/security: ways to sign in, active sessions and CLI tokens, passkeys, and
 * two-factor authentication.
 */
export function Security() {
  return <SecurityBody />;
}
