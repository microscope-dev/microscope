import { useNavigate } from "@solidjs/router";
import { createSignal, For, Show } from "solid-js";

import { sendJson } from "../api";
import { FormError, useAction } from "../auth/forms";
import { useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
import {
  type BrowserSession,
  type CliToken,
  day,
  fetchSessions,
  fetchTokens,
  revokeSession,
  revokeToken,
} from "./api";
import { Loaded, Section, useLoad } from "./Frame";

import styles from "./account.module.css";

const METHOD_LABELS: Record<string, string> = {
  password: "password",
  passkey: "passkey",
  google: "Google",
  github: "GitHub",
  saml: "SSO",
  email_code: "email code",
  login_link: "login link",
  totp: "2FA",
  signup: "sign-up",
};

function sessionTitle(each: BrowserSession): string {
  if (each.browser && each.os) {
    return `${each.browser} on ${each.os}`;
  }
  if (each.browser) {
    return each.browser;
  }
  if (each.os) {
    return each.os;
  }
  return each.current ? "This browser" : "Browser session";
}

function sessionDetail(each: BrowserSession): string {
  const method = each.signInMethod ? METHOD_LABELS[each.signInMethod] : undefined;
  const parts = [
    method
      ? `Signed in with ${method} on ${day(each.createdAt * 1000)}`
      : `Signed in ${day(each.createdAt * 1000)}`,
    each.current ? "active now" : `last active ${day(each.lastSeenAt * 1000)}`,
    `expires ${day(each.expiresAt * 1000)}`,
  ];
  return parts.join(" · ");
}

function BrowserSessionList(props: {
  sessions: () => BrowserSession[];
  onChanged: () => Promise<void>;
}) {
  const revoke = useAction(async (id: number) => {
    await revokeSession(id);
    await props.onChanged();
  });

  return (
    <>
      <ul class={styles.list} aria-label="Browser sessions">
        <For each={props.sessions()}>
          {(each) => (
            <li class={styles.row}>
              <span class={styles.grow}>
                <span class={styles.inline}>
                  <span>{sessionTitle(each)}</span>
                  <Show when={each.current}>
                    <span class={[styles.badge, styles.badgeAccent].join(" ")}>Current</span>
                  </Show>
                </span>
                <span class={styles.muted}>{sessionDetail(each)}</span>
              </span>
              <Show when={!each.current}>
                <Button
                  variant="danger"
                  aria-label={`Revoke ${sessionTitle(each)} session`}
                  aria-disabled={aria(revoke.busy())}
                  onClick={() => void revoke.start(each.id)}
                >
                  Revoke
                </Button>
              </Show>
            </li>
          )}
        </For>
      </ul>
      <FormError error={revoke.error()} />
    </>
  );
}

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
            Run <code>microscope auth login</code> to sign in from a terminal.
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

function SessionsBody() {
  const session = useSession();
  const navigate = useNavigate();
  const [asking, setAsking] = createSignal(false);
  const sessions = useLoad(fetchSessions);
  const tokens = useLoad(fetchTokens);
  // Ends every browser session and revokes every CLI token, this browser's included.
  const everywhere = useAction(async () => {
    await sendJson("POST", "/api/logout/everywhere");
    navigate("/app/login", { replace: true });
    session.signedOut();
  });

  return (
    <>
      <Section title="Browser sessions">
        <Loaded load={sessions} what="your browser sessions">
          {(found) => <BrowserSessionList sessions={found} onChanged={sessions.reload} />}
        </Loaded>
        <div class={styles.footer}>
          <Button variant="danger" onClick={() => setAsking(true)}>
            Sign out everywhere
          </Button>
        </div>
      </Section>
      <Section title="CLI tokens">
        <p class={styles.muted}>
          Each <code>microscope auth login</code> makes a token. Revoke one to sign that terminal
          out.
        </p>
        <Loaded load={tokens} what="your CLI tokens">
          {(found) => <TokenList tokens={found} onChanged={tokens.reload} />}
        </Loaded>
      </Section>
      <Dialog open={asking()} onClose={() => setAsking(false)} title="Sign out everywhere?">
        <p class={styles.muted}>Every browser and terminal will need to sign in again.</p>
        <FormError error={everywhere.error()} />
        <div class={styles.actions}>
          <Button
            variant="danger"
            aria-disabled={aria(everywhere.busy())}
            onClick={() => void everywhere.start()}
          >
            Sign out everywhere
          </Button>
          <Button onClick={() => setAsking(false)} data-autofocus>
            Cancel
          </Button>
        </div>
      </Dialog>
    </>
  );
}

/** /app/account/sessions: active browser sessions and signed-in CLI terminals. */
export function Sessions() {
  return <SessionsBody />;
}
