import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { reportUnauthorized } from "../src/api";
import { mountApp } from "./cloud-api";

const LOADS = { timeout: 5_000 };

beforeEach(() => page.viewport(1440, 900));

afterEach(() => {
  vi.restoreAllMocks();
});

test("a burst of 401s asks who is signed in once, and only a 401 from that signs out", async () => {
  let me = 200;
  let asked = 0;
  let answer: () => void = () => {};

  const { history } = mountApp("/app/account", {
    handle: async (pathname) => {
      if (pathname !== "/api/users/me") return null;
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
    },
  });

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

test("signing out of a session that already ended just goes to sign in", async () => {
  let signedIn = true;
  const { history, requested } = mountApp("/app/account", {
    answers: {
      "/api/users/me/sessions": [],
      "/api/users/me/identities": { has_password: true, identities: [], passkeys: [] },
      "/api/users/me/preferences": { mode: "system", density: "compact" },
      "/api/orgs": [],
      "/api/cli/tokens": [],
    },
    handle: (pathname) => {
      if (pathname === "/api/logout") {
        signedIn = false;
        return Response.json({}, { status: 401 });
      }
      if (!signedIn && pathname !== "/api/local" && pathname !== "/api/features") {
        return Response.json({ error: "sign in" }, { status: 401 });
      }
      return null;
    },
  });
  const visited: string[] = [];
  const set = history.set.bind(history);
  history.set = (change) => {
    visited.push(change.value);
    set(change);
  };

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
  expect(requested.filter((each) => each.endsWith("/api/users/me"))).toHaveLength(1);
});
