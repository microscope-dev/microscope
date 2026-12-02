import { useLocation } from "@solidjs/router";
import { createMemo, createSignal, Match, onCleanup, onSettled, Show, Switch } from "solid-js";

import { sendJson } from "../api";
import { LoadingState } from "../ui/States";
import { dropLinkToken, resendConfirmation, takeLinkToken } from "./api";
import { errorMessage } from "./errors";
import { AuthCard, Field, FormError, formValues, Message, Submit, useAction } from "./forms";
import { useFeatures, useLeaveWhenSignedIn } from "./Login";
import { nextFrom, rememberNext, takeNext, withNext } from "./next";

import styles from "./forms.module.css";

type Spent = "idle" | "working" | "done" | "failed";

/** Spends an emailed link's token once, as soon as the page opens. */
function useSpendToken(spend: (token: string) => Promise<void>) {
  const token = takeLinkToken();
  const [state, setState] = createSignal<Spent>(token ? "working" : "idle");
  const [message, setMessage] = createSignal("");
  onSettled(() => {
    if (token) {
      void spendOnce(token);
    }
  });
  const spendOnce = async (held: string) => {
    try {
      await spend(held);
      setState("done");
    } catch (error) {
      setMessage(errorMessage(error));
      setState("failed");
    } finally {
      dropLinkToken();
    }
  };
  return { held: token !== null, state, message };
}

/** Asks for a fresh confirmation link. services answers the same whether or not one was sent. */
function ResendForm(props: { email: string }) {
  const [sent, setSent] = createSignal(false);
  const resend = useAction(async (email: string) => {
    setSent(false);
    await resendConfirmation(email);
    setSent(true);
  });
  return (
    <form
      class={styles.form}
      aria-label="Send a new confirmation link"
      onSubmit={(event) => {
        const value = formValues(event);
        void resend.start(value("email"));
      }}
    >
      <Field label="Email" name="email" type="email" autocomplete="email" value={props.email} />
      <FormError error={resend.error()} />
      <Show when={sent()}>
        <Message tone="ok">
          If an unconfirmed account uses that address, a new link is on its way.
        </Message>
      </Show>
      <Submit busy={resend.busy()}>Send a new link</Submit>
    </form>
  );
}

/** /app/confirm-email#token=…, from the email sent at signup. Without a token it resends. */
export function ConfirmEmail() {
  const location = useLocation();
  const email = createMemo(() => new URLSearchParams(location.search).get("email") ?? "");
  const spent = useSpendToken(async (token) => {
    await sendJson("POST", "/api/email-confirmations", { token });
  });
  // Signup remembered where it was going; the sign-in link below takes it there. Only the
  // emailed link spends it: asking for a new link here must leave it for that link.
  const [next] = createSignal(spent.held ? takeNext() : "/app");

  return (
    <AuthCard title="Confirm your email">
      <Switch>
        <Match when={spent.state() === "idle"}>
          <p class={styles.note}>
            Lost the email, or did the link stop working? We can send a new one.
          </p>
          <ResendForm email={email()} />
        </Match>
        <Match when={spent.state() === "working"}>
          <LoadingState label="Confirming…" />
        </Match>
        <Match when={spent.state() === "failed"}>
          <Message tone="err">{spent.message()}</Message>
          <ResendForm email={email()} />
        </Match>
        <Match when={spent.state() === "done"}>
          <Message tone="ok">Your email address is confirmed.</Message>
          <a class={styles.inline} href={withNext("/app/login", next())}>
            Sign in
          </a>
        </Match>
      </Switch>
    </AuthCard>
  );
}

/** /app/login-link#token=…, the link in a login code email. It signs this browser in. */
export function LoginLink() {
  // Where the login that sent the email was going, maybe from another tab.
  const [next] = createSignal(takeNext());
  const signedIn = useLeaveWhenSignedIn(next);
  const spent = useSpendToken(async (token) => {
    await sendJson("POST", "/api/login/link", { token });
    await signedIn();
  });

  return (
    <AuthCard title="Signing you in">
      <Switch>
        <Match when={spent.state() === "idle"}>
          <Message tone="err">
            This page needs the link from a login email. <a href="/app/login">Sign in</a>
          </Message>
        </Match>
        <Match when={spent.state() === "failed"}>
          <Message tone="err">
            {spent.message()} Links work once and expire after 15 minutes.
          </Message>
          <a class={styles.inline} href={withNext("/app/login", next())}>
            Sign in again
          </a>
        </Match>
        <Match when={true}>
          <LoadingState label="Signing you in…" />
        </Match>
      </Switch>
    </AuthCard>
  );
}

/** /app/reset-password: ask for a link, or with #token=… from that link, choose a password. */
export function ResetPassword() {
  const features = useFeatures();
  const location = useLocation();
  const [token, setToken] = createSignal(takeLinkToken());
  // The token only lives as long as this page; coming back later starts over.
  onCleanup(dropLinkToken);
  // The emailed link has no ?next, so the request remembered it.
  const [remembered] = createSignal(token() ? takeNext() : null);
  const next = createMemo(() =>
    new URLSearchParams(location.search).has("next")
      ? nextFrom(location.search)
      : (remembered() ?? nextFrom(location.search)),
  );
  const [requested, setRequested] = createSignal<string | null>(null);
  const [changed, setChanged] = createSignal(false);

  const request = useAction(async (email: string) => {
    rememberNext(next());
    await sendJson("POST", "/api/password-resets", { email: email.trim() });
    setRequested(email.trim());
  });

  const choose = useAction(async (password: string, again: string) => {
    if (password !== again) {
      throw new Error("The two passwords are different.");
    }
    await sendJson("POST", "/api/password-resets/complete", { token: token(), password });
    dropLinkToken();
    setChanged(true);
  });

  return (
    <AuthCard title={token() ? "Choose a new password" : "Reset your password"}>
      <Show
        when={features.email}
        fallback={
          <Message tone="info">
            This server cannot send email, so passwords cannot be reset here. Ask whoever runs it.
          </Message>
        }
      >
        <Show
          when={token()}
          fallback={
            <Show
              when={requested()}
              fallback={
                <form
                  class={styles.form}
                  aria-label="Reset your password"
                  onSubmit={(event) => {
                    const value = formValues(event);
                    void request.start(value("email"));
                  }}
                >
                  <p class={styles.note}>
                    Enter your account's email address and we will send you a link to choose a new
                    password.
                  </p>
                  <Field label="Email" name="email" type="email" autocomplete="email" autofocus />
                  <FormError error={request.error()} />
                  <Submit busy={request.busy()}>Send the link</Submit>
                </form>
              }
            >
              {(email) => (
                <Message tone="ok">
                  If an account uses {email()}, a link to reset its password is on its way. It works
                  once, for 30 minutes.
                </Message>
              )}
            </Show>
          }
        >
          <Show
            when={!changed()}
            fallback={
              <>
                <Message tone="ok">
                  Your password is changed, and you are signed out everywhere. Sign in with the new
                  one.
                </Message>
                <a class={styles.inline} href={withNext("/app/login", next())}>
                  Sign in
                </a>
              </>
            }
          >
            <form
              class={styles.form}
              aria-label="Choose a new password"
              onSubmit={(event) => {
                const value = formValues(event);
                void choose.start(value("password"), value("again"));
              }}
            >
              <Field
                label="New password"
                name="password"
                type="password"
                autocomplete="new-password"
                hint="At least 8 characters."
                minLength={8}
                maxLength={256}
                autofocus
              />
              <Field
                label="New password again"
                name="again"
                type="password"
                autocomplete="new-password"
              />
              <FormError error={choose.error()} />
              <Submit busy={choose.busy()}>Change password</Submit>
              <Show when={choose.error()}>
                <button
                  type="button"
                  class={styles.inline}
                  onClick={() => {
                    dropLinkToken();
                    setToken(null);
                  }}
                >
                  Send a new link instead
                </button>
              </Show>
            </form>
          </Show>
        </Show>
      </Show>
      <p class={styles.links}>
        <a href={withNext("/app/login", next())}>Back to sign in</a>
      </p>
    </AuthCard>
  );
}
