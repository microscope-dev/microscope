import type { Page } from "@playwright/test";

import { codeIn, confirmedAccount, expect, linkIn, PASSWORD, person, test } from "./accounts";
import { skipServices } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const accountButton = (page: Page, username: string) =>
  page.getByRole("button", { name: `Account: ${username}` });

async function fillPassword(page: Page, who: string, password: string) {
  await page.getByLabel("Username or email").fill(who);
  await page.getByLabel("Password", { exact: true }).fill(password);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
}

test.describe("email and password", () => {
  test("sign up, confirm the email, and sign in with the emailed code back to next", async ({
    page,
    auth,
  }) => {
    const who = person();
    const next = "/app/dashboards?owner=0";
    await page.goto(`${auth.origin}/app/signup?next=${encodeURIComponent(next)}`);
    await page.getByLabel("Username").fill(who.username);
    await page.getByLabel("Email").fill(who.email);
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByRole("button", { name: "Create account" }).click();
    await expect(page.getByText(`We sent a link to ${who.email}`)).toBeVisible();

    // Signing in before confirming shows an inline error.
    await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(next)}`);
    await fillPassword(page, who.username, who.password);
    await expect(page.getByRole("alert")).toContainText("Email address is not confirmed.");

    const link = linkIn(await auth.mail.next(who.email, /Confirm/u));
    expect(link).toMatch(new RegExp(`^${auth.origin}/app/confirm-email#token=[0-9a-f]+$`, "u"));
    await page.goto(link);
    await expect(page.getByText("Your email address is confirmed.")).toBeVisible();
    expect(new URL(page.url()).hash).toBe("");

    await page.getByRole("link", { name: "Sign in" }).last().click();
    await expect(page).toHaveURL(`${auth.origin}/app/login?next=${encodeURIComponent(next)}`);
    await fillPassword(page, who.email, who.password);
    await expect(page.getByText("We emailed you a 6-digit code.")).toBeVisible();
    const code = codeIn(await auth.mail.next(who.email, /login code/u));
    await page.getByLabel("Code from the email").fill(code);
    await page.getByRole("button", { name: "Continue" }).click();

    await expect(page).toHaveURL(`${auth.origin}${next}`);
    await expect(accountButton(page, who.username)).toBeVisible();
  });

  test("reset a forgotten password by email", async ({ page, auth }) => {
    const who = await confirmedAccount(page, auth);
    await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
    await page.getByRole("link", { name: "Forgot your password?" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/reset-password?next=%2Fapp%2Fmachines`);
    await page.getByLabel("Email").fill(who.email);
    await page.getByRole("button", { name: "Send the link" }).click();
    await expect(page.getByText(`If an account uses ${who.email}`)).toBeVisible();

    const link = linkIn(await auth.mail.next(who.email, /Reset/u));
    await page.goto(link);
    await expect(page.getByRole("heading", { name: "Choose a new password" })).toBeVisible();
    expect(new URL(page.url()).hash).toBe("");

    const fresh = "a whole new password";
    await page.getByLabel("New password", { exact: true }).fill(fresh);
    await page.getByLabel("New password again").fill(`${fresh}!`);
    await page.getByRole("button", { name: "Change password" }).click();
    await expect(page.getByRole("alert")).toContainText("The two passwords are different.");
    await page.getByLabel("New password again").fill(fresh);
    await page.getByRole("button", { name: "Change password" }).click();
    await expect(page.getByText("Your password is changed")).toBeVisible();

    await page.getByRole("link", { name: "Sign in", exact: true }).last().click();
    await fillPassword(page, who.username, PASSWORD);
    await expect(page.getByRole("alert")).toContainText("Invalid username, email, or password.");
    await fillPassword(page, who.username, fresh);
    await page
      .getByLabel("Code from the email")
      .fill(codeIn(await auth.mail.next(who.email, /login code/u)));
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines`);
  });
});

test.describe("without email", () => {
  test("sign up signs in at once, sign out, and a wrong password is refused", async ({
    page,
    cloud,
  }) => {
    const who = person();
    await page.goto(`${cloud.origin}/app/login?next=%2Fapp%2Fmachines`);
    await expect(page.getByRole("link", { name: "Forgot your password?" })).toHaveCount(0);
    await page.getByRole("link", { name: "Create an account" }).click();
    await expect(page).toHaveURL(`${cloud.origin}/app/signup?next=%2Fapp%2Fmachines`);

    await page.getByLabel("Username").fill(who.username);
    await page.getByLabel("Email").fill(who.email);
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByRole("button", { name: "Create account" }).click();
    await expect(page).toHaveURL(`${cloud.origin}/app/machines`);

    await accountButton(page, who.username).click();
    await page.getByRole("menuitem", { name: "Sign out" }).click();
    await page
      .getByRole("dialog", { name: "Sign out?" })
      .getByRole("button", { name: "Sign out" })
      .click();
    await expect(page).toHaveURL(`${cloud.origin}/app/login`);

    await fillPassword(page, who.username, "wrong password");
    await expect(page.getByRole("alert")).toHaveText("Invalid username, email, or password.");
    await fillPassword(page, who.email.toUpperCase(), who.password);
    await expect(page).toHaveURL(`${cloud.origin}/app`);
    await expect(accountButton(page, who.username)).toBeVisible();
  });
});
