import { useLocation, useNavigate } from "@solidjs/router";
import { createEffect, createMemo, createSignal, Show } from "solid-js";

import { useRuntime } from "../runtime";
import { useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { type Challenge, logIn } from "./api";
import { ChallengeStep } from "./Challenge";
import { isStatus } from "./errors";
import { AuthCard, Field, FormError, formValues, Message, Submit, useAction } from "./forms";
import { nextFrom, rememberNext, withNext } from "./next";
import { passkeysSupported, signInWithPasskey } from "./passkeys";

import styles from "./forms.module.css";

/** The features services turned on. Auth pages only exist in cloud mode. */
export function useFeatures() {
  const runtime = useRuntime();
  if (runtime.mode !== "cloud") {
    throw new Error("sign-in pages only exist in cloud mode");
  }
  return runtime.features;
}

/**
 * Sends a signed-in visitor on to where they were going. Sign-in pages call it, so signing in
 * by any route ends the same way, and so does opening one while already signed in.
 */
export function useLeaveWhenSignedIn(next: () => string): () => Promise<void> {
  const session = useSession();
  const navigate = useNavigate();
  createEffect(
    () => [session.account(), next()] as const,
    ([account, target]) => {
      if (account) {
        navigate(target, { replace: true });
      }
    },
  );
  return async () => {
    if (!(await session.refresh())) {
      throw new Error("You signed in, but the server does not know you yet. Try again.");
    }
  };
}

/** Starts a sign-in with Google, GitHub, or org SSO, which leaves the app and comes back. */
export function goToProvider(url: string, next: string): void {
  rememberNext(next);
  window.location.assign(url);
}

export function Login() {
  const features = useFeatures();
  const location = useLocation();
  const next = createMemo(() => nextFrom(location.search));
  const signedIn = useLeaveWhenSignedIn(next);
  const [challenge, setChallenge] = createSignal<Challenge | null>(null);
  const [unconfirmed, setUnconfirmed] = createSignal(false);

  const password = useAction(async (who: string, secret: string) => {
    setUnconfirmed(false);
    // An emailed link may open in another tab; it should land where this tab was going.
    rememberNext(next());
    try {
      const asked = await logIn(who, secret);
      if (asked) {
        setChallenge(asked);
        return;
      }
    } catch (error) {
      if (isStatus(error, 403)) {
        setUnconfirmed(true);
      }
      throw error;
    }
    await signedIn();
  });

  const passkey = useAction(async () => {
    await signInWithPasskey();
    await signedIn();
  });
  const showPasskey = () => features.passkeys && passkeysSupported();
  const sso = () => features.sso.google || features.sso.github || features.sso.saml;

  return (
    <AuthCard title="Sign in">
      <Show
        when={challenge()}
        fallback={
          <>
            <Show when={showPasskey() || sso()}>
              <div class={styles.methods}>
                <Show when={showPasskey()}>
                  <Button aria-disabled={aria(passkey.busy())} onClick={() => void passkey.start()}>
                    Sign in with a passkey
                  </Button>
                </Show>
                <Show when={features.sso.google}>
                  <Button onClick={() => goToProvider("/api/sso/google/start", next())}>
                    Sign in with Google
                  </Button>
                </Show>
                <Show when={features.sso.github}>
                  <Button onClick={() => goToProvider("/api/sso/github/start", next())}>
                    Sign in with GitHub
                  </Button>
                </Show>
                <Show when={features.sso.saml}>
                  <a class={styles.inline} href={withNext("/app/sso", next())}>
                    Sign in with your organization's single sign-on
                  </a>
                </Show>
                <FormError error={passkey.error()} />
              </div>
              <p class={styles.divider}>or</p>
            </Show>
            <form
              class={styles.form}
              aria-label="Sign in with a password"
              onSubmit={(event) => {
                const value = formValues(event);
                void password.start(value("who"), value("password"));
              }}
            >
              <Field label="Username or email" name="who" autocomplete="username" autofocus />
              <Field
                label="Password"
                name="password"
                type="password"
                autocomplete="current-password"
              />
              <FormError error={password.error()} />
              <Show when={unconfirmed()}>
                <Message tone="info">
                  Open the link in the email we sent when you signed up.{" "}
                  <a href="/app/confirm-email">Send a new link</a>
                </Message>
              </Show>
              <Submit busy={password.busy()}>Sign in</Submit>
            </form>
            <p class={styles.links}>
              <a href={withNext("/app/signup", next())}>Create an account</a>
              <Show when={features.email}>
                <a href={withNext("/app/reset-password", next())}>Forgot your password?</a>
              </Show>
            </p>
          </>
        }
      >
        {(asked) => (
          <ChallengeStep
            challenge={asked()}
            onSignedIn={signedIn}
            onStartOver={() => setChallenge(null)}
          />
        )}
      </Show>
    </AuthCard>
  );
}
