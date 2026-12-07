import { isRecord, sendJson } from "../api";

/** A login that needs a second step: a code from an email or from an authenticator app. */
export interface Challenge {
  challenge: string;
  method: "email" | "totp";
}

export function parseChallenge(body: unknown): Challenge | null {
  if (
    isRecord(body) &&
    typeof body.challenge === "string" &&
    (body.method === "email" || body.method === "totp")
  ) {
    return { challenge: body.challenge, method: body.method };
  }
  return null;
}

/** Logs in with a password. Null means done: services set the session cookie. */
export async function logIn(usernameOrEmail: string, password: string): Promise<Challenge | null> {
  const answer = await sendJson("POST", "/api/login", {
    username_or_email: usernameOrEmail.trim(),
    password,
  });
  return parseChallenge(answer);
}

/** Finishes a challenged login with a code, or with a TOTP recovery code. */
export async function answerChallenge(
  challenge: Challenge,
  kind: "code" | "recovery",
  code: string,
): Promise<void> {
  const trimmed = code.replaceAll(/\s/gu, "");
  if (kind === "recovery") {
    await sendJson("POST", "/api/login/recovery", {
      challenge: challenge.challenge,
      recovery_code: trimmed,
    });
  } else if (challenge.method === "totp") {
    await sendJson("POST", "/api/login/totp", { challenge: challenge.challenge, code: trimmed });
  } else {
    await sendJson("POST", "/api/login/code", { challenge: challenge.challenge, code: trimmed });
  }
}

export async function signUp(
  username: string,
  email: string,
  password: string,
  inviteCode?: string,
): Promise<void> {
  const code = inviteCode?.trim();
  await sendJson("POST", "/api/users", {
    username: username.trim(),
    email: email.trim(),
    password,
    ...(code ? { invite_code: code } : {}),
  });
}

export async function startSsoWithInvite(path: string, inviteCode?: string): Promise<string> {
  const code = inviteCode?.trim();
  const body = await sendJson("POST", path, {
    invite_code: code ? code : null,
  });
  if (!isRecord(body) || typeof body.url !== "string") {
    throw new Error("services answered in an unexpected shape");
  }
  return body.url;
}

export async function resendConfirmation(email: string): Promise<void> {
  await sendJson("POST", "/api/email-confirmations/resend", { email: email.trim() });
}

/**
 * The token from an emailed link. Links carry it in the fragment, which never reaches a server
 * log; it leaves the address bar as soon as the page reads it, so it is not in history or a
 * screenshot, and stays here in case the page mounts again.
 */
let held: { path: string; token: string } | null = null;

export function takeLinkToken(): string | null {
  const path = window.location.pathname;
  const token = new URLSearchParams(window.location.hash.slice(1)).get("token");
  if (token) {
    held = { path, token };
    window.history.replaceState(window.history.state, "", path + window.location.search);
  }
  return held?.path === path ? held.token : null;
}

/** Forgets the held link token once it has been spent. */
export function dropLinkToken(): void {
  held = null;
}
