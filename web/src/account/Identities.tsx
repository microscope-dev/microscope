import { For, Show } from "solid-js";

import { FormError, useAction } from "../auth/forms";
import { goToProvider } from "../auth/Login";
import type { Features } from "../runtime";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { connectUrl, disconnect, type Identity, type Methods, waysIn } from "./api";
import { asVerified } from "./Verify";

import styles from "./account.module.css";

export const LAST_WAY = "This is the only way to sign in to your account, so it cannot be removed.";

const PROVIDER_NAMES = { google: "Google", github: "GitHub", saml: "Single sign-on" } as const;

const describe = (identity: Identity) =>
  identity.provider === "saml" && identity.orgName
    ? `${identity.orgName} single sign-on`
    : PROVIDER_NAMES[identity.provider];

/** The password and the outside accounts that sign in to this one. */
export function SignInMethods(props: {
  methods: () => Methods;
  features: Features;
  onChanged: () => Promise<void>;
}) {
  const last = () => waysIn(props.methods()) <= 1;
  const has = (provider: "google" | "github") =>
    props.methods().identities.some((each) => each.provider === provider);
  const offered = () =>
    (["google", "github"] as const).filter((each) => props.features.sso[each] && !has(each));

  const remove = useAction(async (id: number) => {
    await asVerified(() => disconnect(id));
    await props.onChanged();
  });
  const connect = useAction(async (provider: "google" | "github") => {
    const url = await asVerified(() => connectUrl(provider));
    goToProvider(url, "/app/account/security");
  });

  return (
    <>
      <ul class={styles.list} aria-label="Sign-in methods">
        <Show when={props.methods().hasPassword}>
          <li class={styles.row}>
            <span class={styles.grow}>
              <span>Password</span>
            </span>
          </li>
        </Show>
        <For each={props.methods().identities}>
          {(identity) => (
            <li class={styles.row}>
              <span class={styles.grow}>
                <span>{describe(identity)}</span>
                <span class={styles.muted}>{identity.email}</span>
              </span>
              <Button
                variant="danger"
                aria-label={`Disconnect ${describe(identity)} ${identity.email}`}
                aria-disabled={aria(remove.busy() || last())}
                title={last() ? LAST_WAY : undefined}
                onClick={() => {
                  if (!last()) {
                    void remove.start(identity.id);
                  }
                }}
              >
                Disconnect
              </Button>
            </li>
          )}
        </For>
      </ul>
      <Show when={last()}>
        <p class={styles.muted}>{LAST_WAY}</p>
      </Show>
      <FormError error={remove.error() ?? connect.error()} />
      <Show when={offered().length > 0}>
        <div class={styles.actions}>
          <For each={offered()}>
            {(provider) => (
              <Button
                aria-disabled={aria(connect.busy())}
                onClick={() => void connect.start(provider)}
              >
                Connect {PROVIDER_NAMES[provider]}
              </Button>
            )}
          </For>
        </div>
      </Show>
    </>
  );
}
