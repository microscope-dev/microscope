import { createSignal, Show } from "solid-js";

import { answerChallenge, type Challenge } from "./api";
import { Field, FormError, formValues, Submit, useAction } from "./forms";

import styles from "./forms.module.css";

/**
 * The second step of a login: the code services emailed, or a code from an authenticator app,
 * or one of that app's recovery codes.
 */
export function ChallengeStep(props: {
  challenge: Challenge;
  onSignedIn: () => Promise<void>;
  onStartOver: () => void;
}) {
  const [kind, setKind] = createSignal<"code" | "recovery">("code");
  const action = useAction(async (code: string) => {
    await answerChallenge(props.challenge, kind(), code);
    await props.onSignedIn();
  });

  const switchTo = (next: "code" | "recovery") => {
    action.setError(null);
    setKind(next);
  };

  return (
    <form
      class={styles.form}
      aria-label="Second step"
      onSubmit={(event) => {
        const value = formValues(event);
        void action.start(value("code"));
      }}
    >
      <Show
        when={props.challenge.method === "totp"}
        fallback={
          <p class={styles.note}>
            We emailed you a 6-digit code. Enter it here, or open the link in that email on this
            device.
          </p>
        }
      >
        <p class={styles.note}>
          {kind() === "code"
            ? "Enter the 6-digit code from your authenticator app."
            : "Enter one of the recovery codes you saved when you turned on two-factor authentication. Each works once."}
        </p>
      </Show>
      <Show
        when={kind() === "code"}
        fallback={
          <Field label="Recovery code" name="code" autocomplete="off" autofocus maxLength={64} />
        }
      >
        <Field
          label={props.challenge.method === "totp" ? "Authenticator code" : "Code from the email"}
          name="code"
          autocomplete="one-time-code"
          inputMode="numeric"
          pattern="\s*\d{3}\s*\d{3}\s*"
          maxLength={8}
          autofocus
        />
      </Show>
      <FormError error={action.error()} />
      <Submit busy={action.busy()}>Continue</Submit>
      <p class={styles.links}>
        <Show when={props.challenge.method === "totp"}>
          <button
            type="button"
            class={styles.inline}
            onClick={() => switchTo(kind() === "code" ? "recovery" : "code")}
          >
            {kind() === "code" ? "Use a recovery code" : "Use your authenticator app"}
          </button>
        </Show>
        <button type="button" class={styles.inline} onClick={() => props.onStartOver()}>
          Start over
        </button>
      </p>
    </form>
  );
}
