import type { Page } from "@playwright/test";

import { codeIn, confirmedAccount, expect, signedIn, test } from "./accounts";
import { watchErrors } from "./health";
import { expectAccessible, expectNoHorizontalOverflow, skipServices, VIEWPORTS } from "./support";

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
