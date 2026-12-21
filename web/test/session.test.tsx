import { memoryHistory } from "@solidjs/router";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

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

// The app loads each page's code on the way, which takes a while on a busy machine.
const LOADS = { timeout: 5_000 };

beforeEach(() => page.viewport(1440, 900));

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
  await expect.poll(() => history.get(), LOADS).toBe("/app/login?next=%2Fapp%2Forgs%3Ftab%3D1");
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
  await expect
    .element(page.getByRole("region", { name: "Profile" }).getByText("ada@example.com"), LOADS)
    .toBeVisible();

  // services has a bad moment: the check fails, and the person stays signed in.
  me = 503;
  for (let at = 0; at < 5; at += 1) {
    reportUnauthorized();
  }
  await expect.poll(() => asked, LOADS).toBe(2);
  answer();
  // Once that check is done, the next 401 asks again.
  await expect
    .poll(() => {
      reportUnauthorized();
      return asked;
    }, LOADS)
    .toBe(3);
  answer();
  // A fourth check starts only once the third is done.
  await expect
    .poll(() => {
      reportUnauthorized();
      return asked;
    }, LOADS)
    .toBe(4);
  await expect
    .element(page.getByRole("region", { name: "Profile" }).getByText("ada@example.com"), LOADS)
    .toBeVisible();
  expect(history.get()).toBe("/app/account");

  // The session really ended.
  me = 401;
  answer();
  await expect.poll(() => history.get(), LOADS).toBe("/app/login?next=%2Fapp%2Faccount");
  expect(asked).toBe(4);
});

/** services signed in as ada, with `logout` answering the sign-out requests. */
function signedInAs(logout: number) {
  const asked: string[] = [];
  let signedIn = true;
  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    asked.push(`${init?.method ?? "GET"} ${url}`);
    if (url.endsWith("/api/local")) {
      return Promise.resolve(Response.json({ mode: "cloud" }));
    }
    if (url.endsWith("/api/features")) {
      return Promise.resolve(Response.json(FEATURES));
    }
    if (url.endsWith("/api/users/me") && signedIn) {
      return Promise.resolve(Response.json({ username: "ada", email: "ada@example.com" }));
    }
    if (url.endsWith("/api/users/me/sessions") && signedIn) {
      return Promise.resolve(Response.json([]));
    }
    if (url.endsWith("/api/users/me/identities") && signedIn) {
      return Promise.resolve(Response.json({ has_password: true, identities: [], passkeys: [] }));
    }
    if (url.endsWith("/api/users/me/preferences") && signedIn) {
      return Promise.resolve(Response.json({ mode: "system", density: "compact" }));
    }
    if (url.endsWith("/api/orgs") && signedIn) {
      return Promise.resolve(Response.json([]));
    }
    if (url.endsWith("/api/cli/tokens") && signedIn) {
      return Promise.resolve(Response.json([]));
    }
    if (url.includes("/api/logout")) {
      signedIn = false;
      return Promise.resolve(
        logout === 204
          ? new Response(null, { status: 204 })
          : Response.json({}, { status: logout }),
      );
    }
    return Promise.resolve(Response.json({ error: "sign in" }, { status: 401 }));
  });
  const history = memoryHistory("/app/account");
  const visited: string[] = [];
  const set = history.set.bind(history);
  history.set = (change) => {
    visited.push(change.value);
    set(change);
  };
  render(() => <App history={history} />);
  return { asked, history, visited };
}

test("signing out everywhere lands on sign in without asking to come back", async () => {
  const { history, visited } = signedInAs(204);
  await expect
    .element(page.getByRole("region", { name: "Profile" }).getByText("ada@example.com"), LOADS)
    .toBeVisible();
  await userEvent.click(page.getByRole("link", { name: "Security" }));
  await userEvent.click(page.getByRole("button", { name: "Sign out everywhere" }));
  const dialog = page.getByRole("dialog", { name: "Sign out everywhere?" });
  await userEvent.click(dialog.getByRole("button", { name: "Sign out everywhere" }));
  await expect.element(page.getByRole("heading", { name: "Sign in" }), LOADS).toBeVisible();
  expect(history.get()).toBe("/app/login");
  expect(visited.filter((each) => each.includes("next="))).toEqual([]);
});

test("signing out of a session that already ended just goes to sign in", async () => {
  const { asked, history, visited } = signedInAs(401);
  await expect
    .element(page.getByRole("region", { name: "Profile" }).getByText("ada@example.com"), LOADS)
    .toBeVisible();
  await userEvent.click(page.getByRole("button", { name: /^Account:/u }));
  await userEvent.click(page.getByRole("menuitem", { name: "Sign out" }));
  const dialog = page.getByRole("dialog", { name: "Sign out?" });
  await userEvent.click(dialog.getByRole("button", { name: "Sign out" }));
  await expect.element(page.getByRole("heading", { name: "Sign in" }), LOADS).toBeVisible();
  expect(history.get()).toBe("/app/login");
  expect(visited.filter((each) => each.includes("next="))).toEqual([]);
  expect(document.body.textContent).not.toContain("Could not sign out");
  // The 401 was the answer, not news of an expired session to check on.
  expect(asked.filter((each) => each.endsWith("/api/users/me"))).toHaveLength(1);
});
