import { createSignal, Show } from "solid-js";

import { sendJson } from "../api";
import { isStatus } from "../auth/errors";
import { Dismissed, Field, FormError, formValues, Submit, useAction } from "../auth/forms";
import { Dialog } from "../ui/Dialog";

import formStyles from "../auth/forms.module.css";

/** What services says when a change needs the password typed again in the last 10 minutes. */
const NOT_VERIFIED = "confirm it is you first";

const [asking, setAsking] = createSignal<{ done: () => void; cancel: () => void } | null>(null);

/**
 * Runs a change that services guards with a recent password check. When services asks, the
 * password dialog opens, and the change runs again once it is confirmed. Closing the dialog
 * throws Dismissed.
 */
export async function asVerified<T>(run: () => Promise<T>): Promise<T> {
  try {
    return await run();
  } catch (error) {
    if (!(isStatus(error, 403) && error.detail === NOT_VERIFIED)) {
      throw error;
    }
  }
  await new Promise<void>((resolve, reject) => {
    setAsking({ done: resolve, cancel: () => reject(new Dismissed()) });
  });
  return run();
}

/** The password dialog asVerified opens. Account pages mount one. */
export function VerifyDialog() {
  const confirm = useAction(async (password: string) => {
    await sendJson("POST", "/api/users/me/verify", { password });
    const pending = asking();
    setAsking(null);
    pending?.done();
  });
  const close = () => {
    const pending = asking();
    setAsking(null);
    confirm.setError(null);
    pending?.cancel();
  };

  return (
    <Dialog open={asking() !== null} onClose={close} title="Confirm it is you">
      <Show when={asking()}>
        <form
          class={formStyles.form}
          onSubmit={(event) => {
            const value = formValues(event);
            void confirm.start(value("password"));
          }}
        >
          <p class={formStyles.note}>Enter your password to make this change.</p>
          <Field
            label="Password"
            name="password"
            type="password"
            autocomplete="current-password"
            autofocus
          />
          <FormError error={confirm.error()} />
          <Submit busy={confirm.busy()}>Confirm</Submit>
        </form>
      </Show>
    </Dialog>
  );
}
