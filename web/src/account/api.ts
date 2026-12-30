import { getJson, isRecord, sendJson } from "../api";
import { bool, get, list, nullish, num, oneOf, record, send, str } from "../orgs/shape";
import { parsePrefs, type Prefs } from "../prefs";

/** A passkey on the account. Times are Unix seconds. */
export interface Passkey {
  id: number;
  name: string;
  createdAt: number;
  lastUsedAt: number | null;
}

export type Provider = "google" | "github" | "saml";

/** An outside account that signs in to this one. */
export interface Identity {
  id: number;
  provider: Provider;
  email: string;
  orgName: string | null;
}

/** Every way to sign in to the account, from GET /api/users/me/identities. */
export interface Methods {
  hasPassword: boolean;
  identities: Identity[];
  passkeys: Passkey[];
}

/** A CLI login's token. Times are Unix milliseconds. */
export interface CliToken {
  id: number;
  name: string;
  prefix: string;
  createdAt: number;
  lastUsedAt: number | null;
  expiresAt: number;
}

/** An active browser session, from GET /api/users/me/sessions. Times are Unix seconds. */
export interface BrowserSession {
  id: number;
  createdAt: number;
  lastSeenAt: number;
  expiresAt: number;
  current: boolean;
  browser: string | null;
  os: string | null;
  signInMethod: string | null;
}

const rawMethods = record({
  has_password: bool,
  identities: list(
    record({
      id: num,
      provider: oneOf("google", "github", "saml"),
      email: str,
      org_name: nullish(str),
    }),
  ),
  passkeys: list(record({ id: num, name: str, created_at: num, last_used_at: nullish(num) })),
});

const rawToken = record({
  id: num,
  name: str,
  tokenPrefix: str,
  createdAt: num,
  lastUsedAt: nullish(num),
  expiresAt: num,
});

const rawSession = record({
  id: num,
  created_at: num,
  last_seen_at: num,
  expires_at: num,
  current: bool,
  browser: nullish(str),
  os: nullish(str),
  sign_in_method: nullish(str),
});

export async function fetchMethods(): Promise<Methods> {
  const body = await get("/api/users/me/identities", rawMethods);
  return {
    hasPassword: body.has_password,
    identities: body.identities.map((each) => ({
      id: each.id,
      provider: each.provider,
      email: each.email,
      orgName: each.org_name ?? null,
    })),
    passkeys: body.passkeys.map((each) => ({
      id: each.id,
      name: each.name,
      createdAt: each.created_at,
      lastUsedAt: each.last_used_at ?? null,
    })),
  };
}

/** How many ways in there are. services refuses to remove the last one. */
export const waysIn = (methods: Methods): number =>
  (methods.hasPassword ? 1 : 0) + methods.identities.length + methods.passkeys.length;

/** Whether two-factor authentication is on, from GET /api/users/me. */
export async function fetchTotpEnabled(): Promise<boolean> {
  return (await get("/api/users/me", record({ totp_enabled: bool }))).totp_enabled;
}

export async function fetchTokens(): Promise<CliToken[]> {
  return (await get("/api/cli/tokens", list(rawToken))).map((each) => ({
    id: each.id,
    name: each.name,
    prefix: each.tokenPrefix,
    createdAt: each.createdAt,
    lastUsedAt: each.lastUsedAt ?? null,
    expiresAt: each.expiresAt,
  }));
}

export async function removePasskey(id: number): Promise<void> {
  await sendJson("DELETE", `/api/users/me/passkeys/${id}`);
}

export async function disconnect(id: number): Promise<void> {
  await sendJson("DELETE", `/api/users/me/identities/${id}`);
}

export async function revokeToken(id: number): Promise<void> {
  await sendJson("DELETE", `/api/cli/tokens/${id}`);
}

export async function fetchSessions(): Promise<BrowserSession[]> {
  return (await get("/api/users/me/sessions", list(rawSession))).map((each) => ({
    id: each.id,
    createdAt: each.created_at,
    lastSeenAt: each.last_seen_at,
    expiresAt: each.expires_at,
    current: each.current,
    browser: each.browser ?? null,
    os: each.os ?? null,
    signInMethod: each.sign_in_method ?? null,
  }));
}

export async function revokeSession(id: number): Promise<void> {
  await sendJson("DELETE", `/api/users/me/sessions/${id}`);
}

/** Each preference's name on the wire. */
const PREF_FIELDS = {
  mode: "mode",
  density: "density",
  theme: "theme",
  uiFont: "ui_font",
  codeFont: "code_font",
} as const satisfies Record<keyof Prefs, string>;

const PREF_NAMES = Object.keys(PREF_FIELDS) as (keyof Prefs)[];

export function parsePreferences(body: unknown): Prefs {
  if (!isRecord(body)) {
    throw new Error("GET /api/users/me/preferences answered with an unexpected shape");
  }
  return parsePrefs(Object.fromEntries(PREF_NAMES.map((name) => [name, body[PREF_FIELDS[name]]])));
}

export async function fetchPreferences(): Promise<Prefs> {
  return parsePreferences(await getJson("/api/users/me/preferences"));
}

export async function savePreferences(patch: Partial<Prefs>): Promise<Prefs> {
  const wire = Object.fromEntries(
    PREF_NAMES.filter((name) => patch[name] !== undefined).map((name) => [
      PREF_FIELDS[name],
      patch[name],
    ]),
  );
  return parsePreferences(await sendJson("PATCH", "/api/users/me/preferences", wire));
}

const DAY = new Intl.DateTimeFormat(undefined, { dateStyle: "medium" });

/** A date for a list, such as "Dec 2, 2026". */
export const day = (ms: number): string => DAY.format(new Date(ms));

/** Starts connecting Google or GitHub to this account. Returns where to send the browser. */
export async function connectUrl(provider: "google" | "github"): Promise<string> {
  return (await send("POST", `/api/sso/${provider}/connect`, undefined, record({ url: str }))).url;
}
