import { useLocation } from "@solidjs/router";
import { createMemo, createSignal, Show, untrack } from "solid-js";

import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { resendConfirmation, signUp, startSsoWithInvite } from "./api";
import { AuthCard, Field, FormError, formValues, Message, Submit, useAction } from "./forms";
import { goToProvider, useFeatures, useLeaveWhenSignedIn } from "./Login";
import { nextFrom, rememberNext, withNext } from "./next";

import styles from "./forms.module.css";

function takeInitialInviteCode(search: string): string {
  const fromHash = new URLSearchParams(window.location.hash.slice(1)).get("code");
  if (fromHash) {
    window.history.replaceState(
      window.history.state,
      "",
      window.location.pathname + window.location.search,
    );
    return fromHash.trim();
  }
  return new URLSearchParams(search).get("code")?.trim() ?? "";
}

export function Signup() {
  const features = useFeatures();
  const location = useLocation();
  const next = createMemo(() => nextFrom(location.search));
  const signedIn = useLeaveWhenSignedIn(next);
  const [sentTo, setSentTo] = createSignal<string | null>(null);
  const initialCode = untrack(() => takeInitialInviteCode(location.search));
  const hasInitialCode = initialCode !== "";
  const [inviteCode, setInviteCode] = createSignal(initialCode);

  const create = useAction(
    async (username: string, email: string, password: string, code: string) => {
      await signUp(username, email, password, features.inviteOnly ? code : undefined);
      if (features.email) {
        // The account works once its email is confirmed, maybe from another tab.
        rememberNext(next());
        setSentTo(email.trim());
      } else {
        await signedIn();
      }
    },
  );

  const ssoStart = useAction(async (provider: "google" | "github") => {
    const url = await startSsoWithInvite(`/api/sso/${provider}/start`, inviteCode());
    goToProvider(url, next());
  });

  const showSso = () =>
    features.inviteOnly && (features.sso.google || features.sso.github || features.sso.saml);

  const methods = () => (
    <>
      <Show when={showSso()}>
        <div class={styles.methods}>
          <Show when={features.sso.google}>
            <Button
              aria-disabled={aria(ssoStart.busy())}
              onClick={() => void ssoStart.start("google")}
            >
              Sign up with Google
            </Button>
          </Show>
          <Show when={features.sso.github}>
            <Button
              aria-disabled={aria(ssoStart.busy())}
              onClick={() => void ssoStart.start("github")}
            >
              Sign up with GitHub
            </Button>
          </Show>
          <Show when={features.sso.saml}>
            <a class={styles.inline} href={withNext("/app/sso", next())}>
              Sign up with your organization's single sign-on
            </a>
          </Show>
          <FormError error={ssoStart.error()} />
        </div>
        <p class={styles.divider}>or</p>
      </Show>
      <form
        class={styles.form}
        aria-label="Create an account"
        onSubmit={(event) => {
          const value = formValues(event);
          void create.start(value("username"), value("email"), value("password"), inviteCode());
        }}
      >
        <Field
          label="Username"
          name="username"
          autocomplete="username"
          hint="3 to 32 letters, digits, _ or -."
          minLength={3}
          maxLength={32}
          pattern="[A-Za-z0-9_\-]{3,32}"
          autofocus={!features.inviteOnly || hasInitialCode}
        />
        <Field label="Email" name="email" type="email" autocomplete="email" />
        <Field
          label="Password"
          name="password"
          type="password"
          autocomplete="new-password"
          hint="At least 8 characters."
          minLength={8}
          maxLength={256}
        />
        <FormError error={create.error()} />
        <Submit busy={create.busy()}>Create account</Submit>
      </form>
      <p class={styles.links}>
        <a href={withNext("/app/login", next())}>Already have an account? Sign in</a>
      </p>
    </>
  );

  return (
    <Show
      when={sentTo()}
      fallback={
        <Show
          when={features.inviteOnly}
          fallback={<AuthCard title="Create an account">{methods()}</AuthCard>}
        >
          <div class={styles.stack}>
            <h1 class={styles.title}>Create an account</h1>
            <div class={styles.card}>
              <Field
                label="Invite code (required)"
                name="invite_code"
                value={inviteCode()}
                onInput={setInviteCode}
                placeholder="XXXX-XXXX-XXXX"
                required={false}
                autofocus={!hasInitialCode}
              />
            </div>
            <div class={styles.card}>{methods()}</div>
          </div>
        </Show>
      }
    >
      {(email) => (
        <AuthCard title="Create an account">
          <CheckEmail email={email()} />
        </AuthCard>
      )}
    </Show>
  );
}

/** After signing up, or when a confirmation link is gone: wait for the email, or ask again. */
export function CheckEmail(props: { email: string }) {
  const [resent, setResent] = createSignal(false);
  const resend = useAction(async () => {
    setResent(false);
    await resendConfirmation(props.email);
    setResent(true);
  });
  return (
    <div class={styles.form}>
      <Message tone="ok">
        We sent a link to {props.email}. Open it to confirm your address, then sign in.
      </Message>
      <FormError error={resend.error()} />
      <Show when={resent()}>
        <Message tone="info">We sent another link. It can take a minute to arrive.</Message>
      </Show>
      <Button aria-disabled={aria(resend.busy())} onClick={() => void resend.start()}>
        Send the link again
      </Button>
    </div>
  );
}
