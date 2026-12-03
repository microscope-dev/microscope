/**
 * Where to go after signing in. A `next` value comes from the URL, which anyone can write, so it
 * is only ever a path on this site under /app: never another origin, a protocol-relative
 * //host, a backslash trick, or a page whose only job is signing in.
 */

const HOME = "/app";

/** Pages that would only ask to sign in again, or that eat a one-time token. */
const SIGN_IN_PAGES = new Set([
  "/app/login",
  "/app/signup",
  "/app/confirm-email",
  "/app/login-link",
  "/app/reset-password",
  "/app/signed-in",
  "/app/sso",
]);

/** Whether `path` is a page whose only job is signing in. */
export function isSignInPage(path: string): boolean {
  return SIGN_IN_PAGES.has(path.replace(/\/+$/u, ""));
}

const BASE = "https://next.invalid";

/** The path to go to after signing in, or null when `raw` is not a safe one. */
export function safeNext(raw: string | null | undefined): string | null {
  // Browsers treat \ like / and drop tabs and newlines, so //evil.example has many spellings.
  // oxlint-disable-next-line no-control-regex -- control characters are what this rejects
  if (!raw || !raw.startsWith("/") || /[\\\u0000-\u001F\u007F]/u.test(raw)) {
    return null;
  }
  let url: URL;
  try {
    url = new URL(raw, BASE);
  } catch {
    return null;
  }
  const path = url.pathname.replace(/\/+$/u, "") || "/";
  if (url.origin !== BASE || !(path === HOME || path.startsWith(`${HOME}/`))) {
    return null;
  }
  if (SIGN_IN_PAGES.has(path)) {
    return null;
  }
  return `${url.pathname}${url.search}${url.hash}`;
}

/** The `next` query parameter of a search string, made safe; /app when there is none. */
export function nextFrom(search: string): string {
  return safeNext(new URLSearchParams(search).get("next")) ?? HOME;
}

/** A sign-in page's address that comes back to `next` afterwards. */
export function withNext(page: string, next: string): string {
  const safe = safeNext(next);
  return safe && safe !== HOME ? `${page}?${new URLSearchParams({ next: safe })}` : page;
}

const KEY = "microscope-next";
const KEEP_MS = 60 * 60 * 1000;

/**
 * Keeps `next` across a trip away from the app: an identity provider, or an email link opened
 * in another tab. It lasts an hour, about as long as the links in those emails.
 */
export function rememberNext(next: string): void {
  try {
    localStorage.setItem(KEY, JSON.stringify({ next: safeNext(next) ?? HOME, at: Date.now() }));
  } catch {
    // Storage can be disabled; the trip then ends at /app.
  }
}

/** The remembered `next`, once; /app when there is none or it is stale. */
export function takeNext(): string {
  let stored: string | null = null;
  try {
    stored = localStorage.getItem(KEY);
    localStorage.removeItem(KEY);
  } catch {
    return HOME;
  }
  try {
    const value = JSON.parse(stored ?? "null") as { next?: unknown; at?: unknown } | null;
    const fresh = typeof value?.at === "number" && Date.now() - value.at < KEEP_MS;
    return (fresh && typeof value.next === "string" && safeNext(value.next)) || HOME;
  } catch {
    return HOME;
  }
}
