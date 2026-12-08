import { getJson, isRecord, sendJson } from "../api";
import {
  DENSITIES,
  type Density,
  PROFILER_UNITS,
  type ProfilerUnits,
  THEMES,
  type Theme,
} from "../prefs";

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

/** Per-user UI preferences persisted on the server. */
export interface UserPreferences {
  theme: Theme;
  density: Density;
  profilerUnits: ProfilerUnits;
}

const shapeError = (what: string) => new Error(`${what} answered with an unexpected shape`);

const num = (value: unknown): value is number => typeof value === "number";
const str = (value: unknown): value is string => typeof value === "string";
const maybeNum = (value: unknown): value is number | null => value === null || num(value);

const PROVIDERS = new Set<unknown>(["google", "github", "saml"]);

export function parseMethods(body: unknown): Methods {
  const what = "GET /api/users/me/identities";
  if (
    !isRecord(body) ||
    typeof body.has_password !== "boolean" ||
    !Array.isArray(body.identities) ||
    !Array.isArray(body.passkeys)
  ) {
    throw shapeError(what);
  }
  const identities = body.identities.map((each: unknown): Identity => {
    if (
      !isRecord(each) ||
      !num(each.id) ||
      !PROVIDERS.has(each.provider) ||
      !str(each.email) ||
      !(each.org_name === null || each.org_name === undefined || str(each.org_name))
    ) {
      throw shapeError(what);
    }
    return {
      id: each.id,
      provider: each.provider as Provider,
      email: each.email,
      orgName: each.org_name ?? null,
    };
  });
  const passkeys = body.passkeys.map((each: unknown): Passkey => {
    if (
      !isRecord(each) ||
      !num(each.id) ||
      !str(each.name) ||
      !num(each.created_at) ||
      !maybeNum(each.last_used_at ?? null)
    ) {
      throw shapeError(what);
    }
    return {
      id: each.id,
      name: each.name,
      createdAt: each.created_at,
      lastUsedAt: (each.last_used_at as number | null | undefined) ?? null,
    };
  });
  return { hasPassword: body.has_password, identities, passkeys };
}

export async function fetchMethods(): Promise<Methods> {
  return parseMethods(await getJson("/api/users/me/identities"));
}

/** How many ways in there are. services refuses to remove the last one. */
export const waysIn = (methods: Methods): number =>
  (methods.hasPassword ? 1 : 0) + methods.identities.length + methods.passkeys.length;

/** Whether two-factor authentication is on, from GET /api/users/me. */
export async function fetchTotpEnabled(): Promise<boolean> {
  const body = await getJson("/api/users/me");
  if (!isRecord(body) || typeof body.totp_enabled !== "boolean") {
    throw shapeError("GET /api/users/me");
  }
  return body.totp_enabled;
}

export function parseTokens(body: unknown): CliToken[] {
  if (!Array.isArray(body)) {
    throw shapeError("GET /api/cli/tokens");
  }
  return body.map((each: unknown): CliToken => {
    if (
      !isRecord(each) ||
      !num(each.id) ||
      !str(each.name) ||
      !str(each.tokenPrefix) ||
      !num(each.createdAt) ||
      !maybeNum(each.lastUsedAt ?? null) ||
      !num(each.expiresAt)
    ) {
      throw shapeError("GET /api/cli/tokens");
    }
    return {
      id: each.id,
      name: each.name,
      prefix: each.tokenPrefix,
      createdAt: each.createdAt,
      lastUsedAt: (each.lastUsedAt as number | null | undefined) ?? null,
      expiresAt: each.expiresAt,
    };
  });
}

export async function fetchTokens(): Promise<CliToken[]> {
  return parseTokens(await getJson("/api/cli/tokens"));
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

const maybeStr = (value: unknown): value is string | null => value === null || str(value);

export function parseSessions(body: unknown): BrowserSession[] {
  if (!Array.isArray(body)) {
    throw shapeError("GET /api/users/me/sessions");
  }
  return body.map((each: unknown): BrowserSession => {
    if (
      !isRecord(each) ||
      !num(each.id) ||
      !num(each.created_at) ||
      !num(each.last_seen_at) ||
      !num(each.expires_at) ||
      typeof each.current !== "boolean" ||
      !maybeStr(each.browser ?? null) ||
      !maybeStr(each.os ?? null) ||
      !maybeStr(each.sign_in_method ?? null)
    ) {
      throw shapeError("GET /api/users/me/sessions");
    }
    return {
      id: each.id,
      createdAt: each.created_at,
      lastSeenAt: each.last_seen_at,
      expiresAt: each.expires_at,
      current: each.current,
      browser: (each.browser as string | null | undefined) ?? null,
      os: (each.os as string | null | undefined) ?? null,
      signInMethod: (each.sign_in_method as string | null | undefined) ?? null,
    };
  });
}

export async function fetchSessions(): Promise<BrowserSession[]> {
  return parseSessions(await getJson("/api/users/me/sessions"));
}

export async function revokeSession(id: number): Promise<void> {
  await sendJson("DELETE", `/api/users/me/sessions/${id}`);
}

const oneOf = <T extends string>(allowed: readonly T[], value: unknown): value is T =>
  typeof value === "string" && (allowed as readonly string[]).includes(value);

export function parsePreferences(body: unknown): UserPreferences {
  const what = "GET /api/users/me/preferences";
  if (
    !isRecord(body) ||
    !oneOf(THEMES, body.theme) ||
    !oneOf(DENSITIES, body.density) ||
    !oneOf(PROFILER_UNITS, body.profiler_units)
  ) {
    throw shapeError(what);
  }
  return {
    theme: body.theme,
    density: body.density,
    profilerUnits: body.profiler_units,
  };
}

export async function fetchPreferences(): Promise<UserPreferences> {
  return parsePreferences(await getJson("/api/users/me/preferences"));
}

export async function savePreferences(patch: Partial<UserPreferences>): Promise<UserPreferences> {
  const wire: Record<string, string> = {};
  if (patch.theme !== undefined) {
    wire.theme = patch.theme;
  }
  if (patch.density !== undefined) {
    wire.density = patch.density;
  }
  if (patch.profilerUnits !== undefined) {
    wire.profiler_units = patch.profilerUnits;
  }
  return parsePreferences(await sendJson("PATCH", "/api/users/me/preferences", wire));
}

const DAY = new Intl.DateTimeFormat(undefined, { dateStyle: "medium" });

/** A date for a list, such as "Dec 2, 2026". */
export const day = (ms: number): string => DAY.format(new Date(ms));

/** Starts connecting Google or GitHub to this account. Returns where to send the browser. */
export async function connectUrl(provider: "google" | "github"): Promise<string> {
  const body = await sendJson("POST", `/api/sso/${provider}/connect`);
  if (!isRecord(body) || typeof body.url !== "string") {
    throw shapeError(`POST /api/sso/${provider}/connect`);
  }
  return body.url;
}
