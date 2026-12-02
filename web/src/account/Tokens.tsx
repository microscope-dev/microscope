import { For, Show } from "solid-js";

import { FormError, useAction } from "../auth/forms";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
import { type CliToken, day, fetchTokens, revokeToken } from "./api";
import { AccountFrame, Loaded, Section, useLoad } from "./Frame";

import styles from "./account.module.css";

function TokenList(props: { tokens: () => CliToken[]; onChanged: () => Promise<void> }) {
  const revoke = useAction(async (id: number) => {
    await revokeToken(id);
    await props.onChanged();
  });
  return (
    <>
      <Show
        when={props.tokens().length > 0}
        fallback={
          <EmptyState title="No CLI logins">
            Run <code>microscope login</code> to sign in from a terminal.
          </EmptyState>
        }
      >
        <ul class={styles.list} aria-label="CLI tokens">
          <For each={props.tokens()}>
            {(token) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>
                    {token.name} <code class={styles.muted}>{token.prefix}…</code>
                  </span>
                  <span class={styles.muted}>
                    Signed in {day(token.createdAt)},{" "}
                    {token.lastUsedAt === null
                      ? "never used"
                      : `last used ${day(token.lastUsedAt)}`}
                    , expires {day(token.expiresAt)}
                  </span>
                </span>
                <Button
                  variant="danger"
                  aria-label={`Revoke ${token.name} ${token.prefix}`}
                  aria-disabled={aria(revoke.busy())}
                  onClick={() => void revoke.start(token.id)}
                >
                  Revoke
                </Button>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <FormError error={revoke.error()} />
    </>
  );
}

function TokensBody() {
  const tokens = useLoad(fetchTokens);
  return (
    <Section title="Signed-in terminals">
      <p class={styles.muted}>
        Each <code>microscope login</code> makes a token. Revoke one to sign that terminal out.
      </p>
      <Loaded load={tokens} what="your CLI tokens">
        {(found) => <TokenList tokens={found} onChanged={tokens.reload} />}
      </Loaded>
    </Section>
  );
}

/** /app/account/tokens: the terminals signed in with `microscope login`. */
export function Tokens() {
  return (
    <AccountFrame title="CLI tokens">
      <TokensBody />
    </AccountFrame>
  );
}
