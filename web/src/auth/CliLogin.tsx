import { useLocation } from "@solidjs/router";
import { createMemo, createSignal, Match, Show, Switch } from "solid-js";

import { sendJson } from "../api";
import { useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { LoadingState } from "../ui/States";
import { AuthCard, Field, FormError, formValues, Message, Submit, useAction } from "./forms";
import { withNext } from "./next";

import styles from "./forms.module.css";

/** A code like the one `microscope auth login` prints, XXXX-XXXX, or null. */
export function cliCode(text: string | null): string | null {
  const code = (text ?? "").trim().toUpperCase();
  return /^[A-Z0-9]{4}-[A-Z0-9]{4}$/u.test(code) ? code : null;
}

/**
 * /app/cli-login?code=…, where `microscope auth login` sends you. The page shows the code so it can
 * be checked against the terminal before approving, since approving signs that terminal in.
 */
export function CliLogin() {
  const session = useSession();
  const location = useLocation();
  const fromLink = createMemo(() => cliCode(new URLSearchParams(location.search).get("code")));
  const [typed, setTyped] = createSignal<string | null>(null);
  const code = () => typed() ?? fromLink();
  const [approved, setApproved] = createSignal(false);

  const approve = useAction(async (value: string) => {
    await sendJson("POST", "/api/cli/login/approve", { user_code: value });
    setApproved(true);
  });

  return (
    <AuthCard title="Approve CLI login">
      <Switch>
        <Match when={session.account() === undefined}>
          <LoadingState label="Loading…" />
        </Match>
        <Match when={session.account() === null}>
          <p class={styles.note}>Sign in to approve a login from the Microscope CLI.</p>
          <a
            class={styles.inline}
            href={withNext("/app/login", `${location.pathname}${location.search}`)}
          >
            Sign in
          </a>
        </Match>
        <Match when={approved()}>
          <Message tone="ok">
            Your terminal is signed in as {session.account()?.username}. You can close this tab.
          </Message>
        </Match>
        <Match when={code()}>
          {(shown) => (
            <>
              <p class={styles.note}>
                Approve only if this code matches the one in your terminal. Approving signs that
                terminal in as {session.account()?.username}.
              </p>
              <p class={styles.code} aria-label="Confirmation code">
                {shown()}
              </p>
              <FormError error={approve.error()} />
              <Button
                variant="primary"
                aria-disabled={aria(approve.busy())}
                onClick={() => void approve.start(shown())}
              >
                Approve
              </Button>
              <Show when={approve.error()}>
                <button
                  type="button"
                  class={styles.inline}
                  onClick={() => {
                    approve.setError(null);
                    setTyped("");
                  }}
                >
                  Type a different code
                </button>
              </Show>
              <a class={styles.inline} href="/app">
                Cancel
              </a>
            </>
          )}
        </Match>
        <Match when>
          <form
            class={styles.form}
            aria-label="Enter the code from your terminal"
            onSubmit={(event) => {
              const value = formValues(event);
              const found = cliCode(value("code"));
              approve.setError(found ? null : "Codes look like ABCD-1234.");
              if (found) {
                setTyped(found);
              }
            }}
          >
            <Field
              label="Code from your terminal"
              name="code"
              hint="microscope auth login prints it under the link."
              // Room for the spaces a copy from a terminal brings along.
              maxLength={16}
              autofocus
            />
            <FormError error={approve.error()} />
            <Submit busy={false}>Continue</Submit>
          </form>
        </Match>
      </Switch>
    </AuthCard>
  );
}
