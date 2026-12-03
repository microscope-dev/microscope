import { memoryHistory } from "@solidjs/router";
import { afterEach, expect, test, vi } from "vitest";

import { App } from "../src/App";
import { render } from "./render";

const FEATURES = {
  email: true,
  totp: true,
  passkeys: true,
  agents: true,
  sso: { google: false, github: false, saml: false },
};

afterEach(() => {
  vi.restoreAllMocks();
});

test("a page behind sign-in sends you to sign in and back once the session ends", async () => {
  // Signed in at first; then the cookie expires, and the page's own request gets a 401.
  let checks = 0;
  vi.spyOn(window, "fetch").mockImplementation((input) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url.endsWith("/api/local")) {
      return Promise.resolve(Response.json({ mode: "cloud" }));
    }
    if (url.endsWith("/api/features")) {
      return Promise.resolve(Response.json(FEATURES));
    }
    if (url.endsWith("/api/users/me")) {
      checks += 1;
      if (checks === 1) {
        return Promise.resolve(Response.json({ username: "ada", email: "ada@example.com" }));
      }
    }
    return Promise.resolve(Response.json({ error: "sign in" }, { status: 401 }));
  });
  const history = memoryHistory("/app/orgs?tab=1");
  render(() => <App history={history} />);
  await expect.poll(() => history.get()).toBe("/app/login?next=%2Fapp%2Forgs%3Ftab%3D1");
  expect(checks).toBe(2);
});
