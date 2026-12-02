import { useLocation } from "@solidjs/router";
import { createMemo, createSignal, Show } from "solid-js";

import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { resendConfirmation, signUp } from "./api";
import { AuthCard, Field, FormError, formValues, Message, Submit, useAction } from "./forms";
import { useFeatures, useLeaveWhenSignedIn } from "./Login";
import { nextFrom, rememberNext, withNext } from "./next";

import styles from "./forms.module.css";

export function Signup() {
  const features = useFeatures();
  const location = useLocation();
  const next = createMemo(() => nextFrom(location.search));
  const signedIn = useLeaveWhenSignedIn(next);
  const [sentTo, setSentTo] = createSignal<string | null>(null);

  const create = useAction(async (username: string, email: string, password: string) => {
    await signUp(username, email, password);
    if (features.email) {
      // The account works once its email is confirmed, maybe from another tab.
      rememberNext(next());
      setSentTo(email.trim());
    } else {
      await signedIn();
    }
  });

  return (
    <AuthCard title="Create an account">
      <Show
        when={sentTo()}
        fallback={
          <>
            <form
              class={styles.form}
              aria-label="Create an account"
              onSubmit={(event) => {
                const value = formValues(event);
                void create.start(value("username"), value("email"), value("password"));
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
                autofocus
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
        }
      >
        {(email) => <CheckEmail email={email()} />}
      </Show>
    </AuthCard>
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
