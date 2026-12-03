import type { Page, Route } from "@playwright/test";

import { codeIn, confirmedAccount, expect, signedIn, test } from "./accounts";
import { watchErrors } from "./health";
import { orgByApi } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const FLEET = "**/api/fleet**";

async function signIn(page: Page, who: { username: string; password: string }) {
  await page.getByLabel("Username or email").fill(who.username);
  await page.getByLabel("Password", { exact: true }).fill(who.password);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
}

test("an app page that services fails says why in words, and loads on retry", async ({
  page,
  auth,
}) => {
  const errors = await watchErrors(page);
  await signedIn(page, auth);
  await page.setViewportSize(VIEWPORTS.phone);

  // A crash, then the busy answer services gives when its database has no connection free.
  for (const [status, error, said] of [
    [500, "internal error", "Internal error."],
    [503, "the server is busy; try again shortly", "The server is busy. Try again shortly."],
  ] as const) {
    await page.route(FLEET, (route) =>
      route.fulfill({ status, headers: { "Retry-After": "1" }, json: { error } }),
    );
    await page.goto(`${auth.origin}/app/machines`);
    const failed = page.getByRole("alert").filter({ hasText: "Could not load the fleet" });
    await expect(failed).toContainText(said);
    await expect(page.getByRole("main")).not.toContainText("/api/");
    await expectNoHorizontalOverflow(page);
    await page.unroute(FLEET);
  }
  await expectAccessible(page);

  await page
    .getByRole("alert")
    .filter({ hasText: "Could not load the fleet" })
    .getByRole("button", { name: "Try again" })
    .click();
  await expect(page.getByText("No machines yet")).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
  expect(errors()).toEqual([]);
});

test("a rate-limited login code says how long to wait, and works after", async ({ page, auth }) => {
  const errors = await watchErrors(page);
  const who = await confirmedAccount(page, auth);
  await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
  await signIn(page, who);
  const code = codeIn(await auth.mail.next(who.email, /login code/u));

  await page.route("**/api/login/code", (route) =>
    route.fulfill({
      status: 429,
      headers: { "Retry-After": "30" },
      json: { error: "too many tries; try again later" },
    }),
  );
  await page.getByLabel("Code from the email").fill(code);
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page.getByRole("alert")).toHaveText("Too many tries. Try again in 30 seconds.");
  await expectAccessible(page);

  await page.unroute("**/api/login/code");
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/machines`);
  expect(errors()).toEqual([]);
});

test("a session that expires mid-use sends to sign in, and back to the same page", async ({
  page,
  auth,
}) => {
  const errors = await watchErrors(page);
  const who = await confirmedAccount(page, auth);
  await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
  await signIn(page, who);
  await page
    .getByLabel("Code from the email")
    .fill(codeIn(await auth.mail.next(who.email, /login code/u)));
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page.getByText("No machines yet")).toBeVisible();

  // The cookie expires while the page is open; the next page's requests are refused.
  await page.context().clearCookies();
  await page.getByRole("link", { name: "Enrollment keys" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/login?next=%2Fapp%2Fmachines%2Fkeys`);

  await signIn(page, who);
  await page
    .getByLabel("Code from the email")
    .fill(codeIn(await auth.mail.next(who.email, /login code/u)));
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/machines/keys`);
  await expect(page.getByRole("alert")).toHaveCount(0);
  expect(errors()).toEqual([]);
});

test("a session that expires on the live profiler sends to sign in once its queries fail", async ({
  page,
  auth,
}) => {
  const errors = await watchErrors(page);
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Expiring "));
  await page.goto(`${auth.origin}/app/profiler/live?org=${org}`);
  const range = page.getByRole("group", { name: "Fleet scope" }).getByLabel("Time range");
  await expect(range).toBeVisible();
  let checks = 0;
  page.on("request", (request) => {
    if (new URL(request.url()).pathname === "/api/users/me") {
      checks += 1;
    }
  });

  // The fleet Worker's queries get the 401s, not the page's own requests. Hold the ones a new
  // window sends while still signed in, end the session, then let them go without it, so the
  // live stream cannot see the 401 first and leave the page before the test changes window.
  const held: Route[] = [];
  let holding = true;
  await page.context().route("**/api/query/**", async (route) => {
    if (holding) {
      held.push(route);
    } else {
      await route.continue();
    }
  });
  await range.selectOption({ label: "Last 6 hours" });
  await expect.poll(() => held.length).toBeGreaterThan(0);
  holding = false;
  await page.context().clearCookies();
  for (const route of held) {
    // Fetched again with the context's cookies, now none, and services' answer passed back.
    const headers = { ...route.request().headers() };
    delete headers.cookie;
    await route.fulfill({ response: await route.fetch({ headers }) });
  }
  await expect(page).toHaveURL(/\/app\/login\?next=%2Fapp%2Fprofiler%2Flive/u);
  // Every 401 at once shares one check of who is signed in.
  expect(checks).toBe(1);
  expect(errors()).toEqual([]);
});

test("a slow services shows app pages loading, then their data, at phone width", async ({
  page,
  auth,
}) => {
  const errors = await watchErrors(page);
  await signedIn(page, auth);
  await page.setViewportSize(VIEWPORTS.phone);
  let release: () => void = () => {};
  const held = new Promise<void>((done) => {
    release = done;
  });
  await page.route(FLEET, async (route) => {
    await held;
    await route.fallback();
  });
  await page.goto(`${auth.origin}/app/machines`);
  await expect(page.getByText("Loading the fleet…")).toBeVisible();
  await expectNoHorizontalOverflow(page);
  await expectAccessible(page);
  release();
  await expect(page.getByText("No machines yet")).toBeVisible();
  await expect(page.getByText("Loading the fleet…")).toHaveCount(0);
  await expectNoHorizontalOverflow(page);
  expect(errors()).toEqual([]);
});
