import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { nextFrom, safeNext, withNext } from "../src/auth/next";

describe("next after sign-in", () => {
  test.each([
    ["/app", "/app"],
    ["/app/machines", "/app/machines"],
    ["/app/dashboards?range=15m#x", "/app/dashboards?range=15m#x"],
    ["/app/account/", "/app/account/"],
  ])("%s is kept", (raw, kept) => {
    expect(safeNext(raw)).toBe(kept);
  });

  test.each([
    null,
    "",
    "app",
    "//evil.example/app",
    "/\\evil.example/app",
    "/\tevil.example",
    "\n//evil.example",
    "https://evil.example/app",
    "javascript:alert(1)",
    "/app/../evil",
    "/app/%2e%2e/evil",
    "/appx",
    "/",
    "/api/logout",
    "/app/login",
    "/app/login/",
    "/app/login-link",
    "/app/reset-password",
    "/app/signed-in",
  ])("%j is refused", (raw) => {
    expect(safeNext(raw)).toBeNull();
  });

  test("anything it keeps is a path on this site under /app", () => {
    fc.assert(
      fc.property(fc.string(), (raw) => {
        const kept = safeNext(raw);
        if (kept !== null) {
          const url = new URL(kept, "https://site.example");
          expect(url.origin).toBe("https://site.example");
          expect(url.pathname === "/app" || url.pathname.startsWith("/app/")).toBe(true);
        }
      }),
    );
  });

  test("withNext round-trips through nextFrom and drops the default", () => {
    const href = withNext("/app/login", "/app/machines?owner=acme");
    expect(href).toBe("/app/login?next=%2Fapp%2Fmachines%3Fowner%3Dacme");
    expect(nextFrom(new URL(href, "https://x.example").search)).toBe("/app/machines?owner=acme");
    expect(withNext("/app/login", "/app")).toBe("/app/login");
    expect(withNext("/app/login", "//evil.example")).toBe("/app/login");
    expect(nextFrom("?next=//evil.example")).toBe("/app");
  });
});
