import { useLocation, useNavigate } from "@solidjs/router";
import {
  createEffect,
  createMemo,
  createSignal,
  Match,
  onCleanup,
  onSettled,
  Show,
  Switch,
} from "solid-js";

import { getJson, isRecord } from "../api";
import { useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { LoadingState } from "../ui/States";
import { toast } from "../ui/Toast";
import { startSsoWithInvite } from "./api";
import { ChallengeStep } from "./Challenge";
import { errorMessage } from "./errors";
import { AuthCard, Field, FormError, formValues, Message, Submit, useAction } from "./forms";
import { goToProvider, useFeatures, useLeaveWhenSignedIn } from "./Login";
import { nextFrom, takeNext, withNext } from "./next";

import styles from "./forms.module.css";

const KEY_KEY = "microscope-sso-key";

/** An org's connection key, from a pasted sign-in link (…/app/sso#key=…) or the bare key. */
export function keyFrom(text: string): string | null {
  const trimmed = text.trim();
  const fragment = trimmed.includes("#") ? trimmed.slice(trimmed.indexOf("#") + 1) : trimmed;
  const key = new URLSearchParams(fragment).get("key") ?? fragment;
  return /^[0-9a-f]{32}$/u.test(key) ? key : null;
}

function rememberedKey(): string | null {
  try {
    return keyFrom(localStorage.getItem(KEY_KEY) ?? "");
  } catch {
    return null;
  }
}

function rememberKey(key: string | null): void {
  try {
    if (key) {
      localStorage.setItem(KEY_KEY, key);
    } else {
      localStorage.removeItem(KEY_KEY);
    }
  } catch {
    // Storage can be disabled; the link works without it.
  }
}

async function orgName(key: string): Promise<string> {
  const body = await getJson(`/api/sso/saml/${key}`);
  if (!isRecord(body) || typeof body.org_name !== "string") {
    throw new Error("services described the organization in an unexpected shape");
  }
  return body.org_name;
}

/**
 * /app/sso: sign in through an organization's SAML identity provider. The org's sign-in link
 * carries its connection key in the fragment; without one, the page asks for the link and
 * remembers the last org that worked.
 */
export function Sso() {
  const features = useFeatures();
  const location = useLocation();
  const next = createMemo(() => nextFrom(location.search));
  useLeaveWhenSignedIn(next);
  const fromLink = keyFrom(window.location.hash.slice(1));
  if (fromLink) {
    window.history.replaceState(window.history.state, "", location.pathname + location.search);
  }
  const [key, setKey] = createSignal<string | null>(fromLink ?? rememberedKey());
  const [org, setOrg] = createSignal<string | null>(null);
  const [inviteCode, setInviteCode] = createSignal("");

  const proceed = useAction(async () => {
    const startPath = `/api/sso/saml/${key() ?? ""}/start`;
    const code = inviteCode().trim();
    if (features.inviteOnly && code) {
      const url = await startSsoWithInvite(startPath, code);
      goToProvider(url, next());
    } else {
      goToProvider(startPath, next());
    }
  });

  const find = useAction(async (candidate: string | null) => {
    setOrg(null);
    if (!candidate) {
      throw new Error("That is not a single sign-on link. Ask your organization's admin for it.");
    }
    try {
      setOrg(await orgName(candidate));
    } catch (error) {
      rememberKey(null);
      throw new Error(`That single sign-on link does not work. ${errorMessage(error)}`, {
        cause: error,
      });
    }
    setKey(candidate);
    rememberKey(candidate);
  });

  onSettled(() => {
    const start = key();
    if (start && features.sso.saml) {
      void find.start(start);
    }
  });

  return (
    <AuthCard title="Single sign-on">
      <Show
        when={features.sso.saml}
        fallback={
          <Message tone="info">This server does not offer organization single sign-on.</Message>
        }
      >
        <Switch>
          <Match when={org()}>
            {(name) => (
              <>
                <p class={styles.note}>Sign in through {name()}'s identity provider.</p>
                <Show when={features.inviteOnly}>
                  <Field
                    label="Invite code (new accounts only)"
                    name="invite_code"
                    value={inviteCode()}
                    onInput={setInviteCode}
                    placeholder="XXXX-XXXX-XXXX"
                    hint="Leave blank if you already have a Microscope account."
                    required={false}
                  />
                </Show>
                <FormError error={proceed.error()} />
                <Button
                  variant="primary"
                  aria-disabled={aria(proceed.busy())}
                  onClick={() => void proceed.start()}
                >
                  Continue to {name()}
                </Button>
                <button
                  type="button"
                  class={styles.inline}
                  onClick={() => {
                    rememberKey(null);
                    setKey(null);
                    setOrg(null);
                    setInviteCode("");
                  }}
                >
                  Use another organization
                </button>
              </>
            )}
          </Match>
          <Match when={find.busy()}>
            <LoadingState label="Finding your organization…" />
          </Match>
          <Match when>
            <form
              class={styles.form}
              aria-label="Find your organization"
              onSubmit={(event) => {
                const value = formValues(event);
                void find.start(keyFrom(value("link")));
              }}
            >
              <Field
                label="Your organization's sign-in link"
                name="link"
                hint="Your admin finds it in the organization's single sign-on settings."
                autofocus
              />
              <FormError error={find.error()} />
              <Submit busy={find.busy()}>Continue</Submit>
            </form>
          </Match>
        </Switch>
      </Show>
      <p class={styles.links}>
        <a href={withNext("/app/login", next())}>Other ways to sign in</a>
      </p>
    </AuthCard>
  );
}

interface Finish {
  error: string | null;
  notice: string | null;
  challenge: string | null;
}

/** What services put in the fragment of /app/signed-in. Kept in case the page mounts again. */
let finished: Finish | null = null;

function takeFinish(): Finish {
  const hash = window.location.hash.slice(1);
  if (hash !== "" || finished === null) {
    const params = new URLSearchParams(hash);
    finished = {
      error: params.get("error"),
      notice: params.get("notice"),
      challenge: params.get("method") === "totp" ? params.get("challenge") : null,
    };
    if (hash !== "") {
      window.history.replaceState(window.history.state, "", window.location.pathname);
    }
  }
  return finished;
}

/**
 * /app/signed-in, where services sends the browser back after Google, GitHub, or SAML. A
 * signed-in visitor goes on to where the trip started, with any message as a toast; anyone
 * else sees the message here, or the two-factor step.
 */
export function SignedIn() {
  const session = useSession();
  const navigate = useNavigate();
  const finish = takeFinish();
  const [next] = createSignal(takeNext());
  // Once this page is left, its message is old news; going back to it shows nothing stale.
  onCleanup(() => {
    finished = null;
  });

  createEffect(
    () => session.account(),
    (account) => {
      if (!account) {
        return;
      }
      if (finish.error) {
        toast({ message: finish.error, tone: "err", timeout: 0 });
      } else if (finish.notice) {
        toast({ message: finish.notice, tone: "ok" });
      }
      finished = null;
      navigate(next(), { replace: true });
    },
  );

  const signInAgain = () => (
    <p class={styles.links}>
      <a href={withNext("/app/login", next())}>Back to sign in</a>
      <a href={withNext("/app/signup", next())}>Create an account</a>
    </p>
  );

  return (
    <AuthCard title="Signing you in">
      <Switch>
        <Match when={session.account() === undefined || session.account()}>
          <LoadingState label="Signing you in…" />
        </Match>
        <Match when={finish.error}>
          {(error) => (
            <>
              <Message tone="err">{error()}</Message>
              {signInAgain()}
            </>
          )}
        </Match>
        <Match when={finish.challenge}>
          {(challenge) => (
            <ChallengeStep
              challenge={{ challenge: challenge(), method: "totp" }}
              onSignedIn={async () => {
                if (!(await session.refresh())) {
                  throw new Error("You signed in, but the server does not know you yet.");
                }
              }}
              onStartOver={() => navigate(withNext("/app/login", next()))}
            />
          )}
        </Match>
        <Match when={finish.notice}>
          {(notice) => (
            <>
              <Message tone="info">{notice()}</Message>
              {signInAgain()}
            </>
          )}
        </Match>
        <Match when>
          <Message tone="err">Signing in did not finish. Try again.</Message>
          {signInAgain()}
        </Match>
      </Switch>
    </AuthCard>
  );
}
