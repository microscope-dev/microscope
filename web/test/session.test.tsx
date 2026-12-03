import { memoryHistory } from "@solidjs/router";
import { afterEach, expect, test, vi } from "vitest";
import { page } from "vitest/browser";

import { reportUnauthorized } from "../src/api";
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

test("a burst of 401s asks who is signed in once, and only a 401 from that signs out", async () => {
  let me = 200;
  let asked = 0;
  let answer: () => void = () => {};
  vi.spyOn(window, "fetch").mockImplementation(async (input) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url.endsWith("/api/local")) {
      return Response.json({ mode: "cloud" });
    }
    if (url.endsWith("/api/features")) {
      return Response.json(FEATURES);
    }
    if (url.endsWith("/api/users/me")) {
      asked += 1;
      if (asked > 1) {
        // Held, so every 401 below lands while the first check is out.
        await new Promise<void>((done) => {
          answer = done;
        });
      }
      return me === 200
        ? Response.json({ username: "ada", email: "ada@example.com" })
        : Response.json({ error: "no" }, { status: me });
    }
    return new Response("not here", { status: 404 });
  });
  const history = memoryHistory("/app/account");
  render(() => <App history={history} />);
  await expect.element(page.getByText("ada@example.com")).toBeVisible();

  // services has a bad moment: the check fails, and the person stays signed in.
  me = 503;
  for (let at = 0; at < 5; at += 1) {
    reportUnauthorized();
  }
  await expect.poll(() => asked).toBe(2);
  answer();
  // Once that check is done, the next 401 asks again.
  await expect
    .poll(() => {
      reportUnauthorized();
      return asked;
    })
    .toBe(3);
  answer();
  // A fourth check starts only once the third is done.
  await expect
    .poll(() => {
      reportUnauthorized();
      return asked;
    })
    .toBe(4);
  await expect.element(page.getByText("ada@example.com")).toBeVisible();
  expect(history.get()).toBe("/app/account");

  // The session really ended.
  me = 401;
  answer();
  await expect.poll(() => history.get()).toBe("/app/login?next=%2Fapp%2Faccount");
  expect(asked).toBe(4);
});
