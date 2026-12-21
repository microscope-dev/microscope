import type { Page } from "@playwright/test";

import { codeIn, confirmedAccount, expect, signedIn, test } from "./accounts";
import { watchErrors } from "./health";
import { skipServices } from "./support";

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

  await page.route(FLEET, (route) =>
    route.fulfill({ status: 500, json: { error: "internal error" } }),
  );
  await page.goto(`${auth.origin}/app/machines`);
  const failed = page.getByRole("alert").filter({ hasText: "Could not load the fleet" });
  await expect(failed).toContainText("Internal error.");
  await expect(page.getByRole("main")).not.toContainText("/api/");

  await page.unroute(FLEET);
  await failed.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByText("No machines yet")).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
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

  await page.context().clearCookies();
  await page.getByRole("button", { name: "Enrollment keys" }).click();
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
