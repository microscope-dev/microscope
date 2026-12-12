import type { Page } from "@playwright/test";

import {
  confirmedAccount,
  codeIn,
  expect,
  linkIn,
  PASSWORD,
  person,
  signedIn,
  test,
} from "./accounts";
import {
  cloudApp,
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  VIEWPORTS,
} from "./support";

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
    await expectAccessible(page);
    await page.getByLabel("Username").fill(who.username);
    await page.getByLabel("Email").fill(who.email);
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByRole("button", { name: "Create account" }).click();
    await expect(page.getByText(`We sent a link to ${who.email}`)).toBeVisible();

    // Signing in before confirming says what to do.
    await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(next)}`);
    await fillPassword(page, who.username, who.password);
    await expect(page.getByRole("alert")).toContainText("Email address is not confirmed.");
    await expect(page.getByRole("link", { name: "Send a new link" })).toBeVisible();

    const link = linkIn(await auth.mail.next(who.email, /Confirm/u));
    expect(link).toMatch(new RegExp(`^${auth.origin}/app/confirm-email#token=[0-9a-f]+$`, "u"));
    await page.goto(link);
    await expect(page.getByText("Your email address is confirmed.")).toBeVisible();
    // The token leaves the address bar as soon as the page reads it.
    expect(new URL(page.url()).hash).toBe("");
    await expectAccessible(page);

    await page.getByRole("link", { name: "Sign in" }).last().click();
    await expect(page).toHaveURL(`${auth.origin}/app/login?next=${encodeURIComponent(next)}`);
    await fillPassword(page, who.email, who.password);
    await expect(page.getByText("We emailed you a 6-digit code.")).toBeVisible();
    await expectAccessible(page);
    const code = codeIn(await auth.mail.next(who.email, /login code/u));
    await page.getByLabel("Code from the email").fill(code);
    await page.getByRole("button", { name: "Continue" }).click();

    await expect(page).toHaveURL(`${auth.origin}${next}`);
    await expect(accountButton(page, who.username)).toBeVisible();
  });

  test("the link in a login email signs in another tab and lands on next", async ({
    page,
    browser,
    auth,
  }) => {
    const who = await confirmedAccount(page, auth);
    await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
    await fillPassword(page, who.username, who.password);
    await expect(page.getByLabel("Code from the email")).toBeVisible();

    const mail = await auth.mail.next(who.email, /login code/u);
    const other = await page.context().newPage();
    await other.goto(linkIn(mail));
    await expect(other).toHaveURL(`${auth.origin}/app/machines`);
    await expect(accountButton(other, who.username)).toBeVisible();

    // The link works once; the code from the same email no longer does.
    await page.getByLabel("Code from the email").fill(codeIn(mail));
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page.getByRole("alert")).toContainText("Login code is invalid or has expired.");
    // A browser that is not signed in shows the refusal; this one would just move on.
    const elsewhere = await browser.newContext();
    const stranger = await elsewhere.newPage();
    await stranger.goto(linkIn(mail));
    await expect(stranger.getByRole("alert")).toContainText(
      "Login link is invalid or has expired.",
    );
    await elsewhere.close();
  });

  test("a wrong emailed code is refused and a right one still works", async ({ page, auth }) => {
    const who = await confirmedAccount(page, auth);
    await page.goto(`${auth.origin}/app/login`);
    await fillPassword(page, who.username, who.password);
    // The code step takes the focus from the password form it replaced.
    await expect(page.getByLabel("Code from the email")).toBeFocused();
    const code = codeIn(await auth.mail.next(who.email, /login code/u));
    const wrong = code === "000000" ? "111111" : "000000";
    await page.getByLabel("Code from the email").fill(wrong);
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page.getByRole("alert")).toContainText("Login code is invalid or has expired.");
    await page.getByLabel("Code from the email").fill(code);
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app`);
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
    expect(link).toMatch(new RegExp(`^${auth.origin}/app/reset-password#token=`, "u"));
    await page.goto(link);
    await expect(page.getByRole("heading", { name: "Choose a new password" })).toBeVisible();
    expect(new URL(page.url()).hash).toBe("");
    await expectAccessible(page);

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

  test("links that do not work say so and offer a way on", async ({ page, auth }) => {
    await page.goto(`${auth.origin}/app/login-link#token=${"ab".repeat(32)}`);
    await expect(page.getByRole("alert")).toContainText("Login link is invalid or has expired.");
    await expect(page.getByRole("link", { name: "Sign in again" })).toBeVisible();

    await page.goto(`${auth.origin}/app/confirm-email?email=x%40example.test#token=00`);
    await expect(page.getByRole("alert")).toContainText(
      "Confirmation link is invalid or has expired.",
    );
    await expect(page.getByLabel("Email")).toHaveValue("x@example.test");
    await page.getByRole("button", { name: "Send a new link" }).click();
    await expect(page.getByText("If an unconfirmed account uses that address")).toBeVisible();
    await expectAccessible(page);

    await page.goto(`${auth.origin}/app/reset-password#token=${"cd".repeat(32)}`);
    await page.getByLabel("New password", { exact: true }).fill("long enough password");
    await page.getByLabel("New password again").fill("long enough password");
    await page.getByRole("button", { name: "Change password" }).click();
    await expect(page.getByRole("alert")).toContainText(
      "Password reset link is invalid or has expired.",
    );
    await page.getByRole("button", { name: "Send a new link instead" }).click();
    await expect(page.getByRole("heading", { name: "Reset your password" })).toBeVisible();
    // Coming back with the browser's Back button starts over rather than reusing the dead token.
    await page.getByRole("link", { name: "Back to sign in" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/login`);
    await page.goBack();
    await expect(page.getByRole("heading", { name: "Reset your password" })).toBeVisible();
  });

  test("a reset link left unused is forgotten once the page is left", async ({ page, auth }) => {
    await page.goto(`${auth.origin}/app/reset-password#token=${"ef".repeat(32)}`);
    await expect(page.getByRole("heading", { name: "Choose a new password" })).toBeVisible();
    await page.getByRole("link", { name: "Back to sign in" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/login`);
    await page.goBack();
    await expect(page.getByRole("heading", { name: "Reset your password" })).toBeVisible();
  });

  test("asking for a new confirmation link keeps where signup was going", async ({
    page,
    auth,
  }) => {
    const who = person();
    const next = "/app/machines";
    await page.goto(`${auth.origin}/app/signup?next=${encodeURIComponent(next)}`);
    await page.getByLabel("Username").fill(who.username);
    await page.getByLabel("Email").fill(who.email);
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByRole("button", { name: "Create account" }).click();
    await expect(page.getByText(`We sent a link to ${who.email}`)).toBeVisible();

    await page.goto(`${auth.origin}/app/confirm-email`);
    await expect(page.getByRole("button", { name: "Send a new link" })).toBeVisible();
    // The email opens in a new tab, as a mail client would.
    const opened = await page.context().newPage();
    await opened.goto(linkIn(await auth.mail.next(who.email, /Confirm/u)));
    await expect(opened.getByText("Your email address is confirmed.")).toBeVisible();
    await expect(opened.getByRole("link", { name: "Sign in" }).last()).toHaveAttribute(
      "href",
      `/app/login?next=${encodeURIComponent(next)}`,
    );
  });

  test("a late answer from before a login link signed in does not sign the page out", async ({
    page,
    auth,
  }) => {
    const who = await confirmedAccount(page, auth);
    const login = await page.request.post(`${auth.origin}/api/login`, {
      data: { username_or_email: who.username, password: who.password },
    });
    expect(login.status()).toBe(202);
    const link = linkIn(await auth.mail.next(who.email, /login code/u));

    // Hold the page's first question, asked signed out, until the one after the link is answered.
    let asked = 0;
    let first: (() => Promise<void>) | null = null;
    await page.route("**/api/users/me", async (route) => {
      asked += 1;
      const response = await route.fetch();
      if (asked === 1) {
        first = () => route.fulfill({ response });
        return;
      }
      await route.fulfill({ response });
      await first?.();
    });
    const late = page.waitForResponse(
      (response) => response.url().endsWith("/api/users/me") && response.status() === 401,
    );

    await page.goto(link);
    await expect(accountButton(page, who.username)).toBeVisible();
    await late;
    // Let the page handle the late 401 before looking again.
    for (let frame = 0; frame < 3; frame += 1) {
      await page.evaluate(
        () =>
          new Promise<void>((done) => {
            requestAnimationFrame(() => done());
          }),
      );
    }
    await expect(accountButton(page, who.username)).toBeVisible();
    await expect(page.getByRole("link", { name: "Sign in", exact: true })).toHaveCount(0);
  });

  test("repeated wrong passwords lock the account and the page says how long", async ({
    page,
    auth,
  }) => {
    const who = await confirmedAccount(page, auth);
    for (let attempt = 0; attempt < 5; attempt += 1) {
      const wrong = await page.request.post(`${auth.origin}/api/login`, {
        data: { username_or_email: who.username, password: "not the password" },
      });
      expect(wrong.status()).toBe(401);
    }
    await page.goto(`${auth.origin}/app/login`);
    await fillPassword(page, who.username, who.password);
    await expect(page.getByRole("alert")).toHaveText(
      "Too many wrong passwords. Try again in 1 minute.",
    );
    await expectAccessible(page);
  });

  test("already signed in, the sign-in pages send you on", async ({ page, auth }) => {
    await signedIn(page, auth);
    await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
    await expect(page).toHaveURL(`${auth.origin}/app/machines`);
    await page.goto(`${auth.origin}/app/signup`);
    await expect(page).toHaveURL(`${auth.origin}/app`);
    await page.goto(`${auth.origin}/app/sso?next=%2Fapp%2Fmachines`);
    await expect(page).toHaveURL(`${auth.origin}/app/machines`);
  });
});

test.describe("without email", () => {
  test("sign up signs in at once, and a wrong password is refused", async ({ page, cloud }) => {
    const who = person();
    await page.goto(`${cloud.origin}/app/login?next=%2Fapp%2Fmachines`);
    await expect(page.getByRole("link", { name: "Forgot your password?" })).toHaveCount(0);
    await page.getByRole("link", { name: "Create an account" }).click();
    await expect(page).toHaveURL(`${cloud.origin}/app/signup?next=%2Fapp%2Fmachines`);

    // services checks the username; the browser would stop a bad one first.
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

  test("a taken username is refused inline", async ({ page, cloud }) => {
    const who = person();
    const made = await page.request.post(`${cloud.origin}/api/users`, { data: who });
    expect(made.status()).toBe(201);
    await page.context().clearCookies();
    await page.goto(`${cloud.origin}/app/signup`);
    await page.getByLabel("Username").fill(who.username);
    await page.getByLabel("Email").fill(`other-${who.email}`);
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByRole("button", { name: "Create account" }).click();
    await expect(page.getByRole("alert")).toHaveText("Username or email is already taken.");
  });

  test("next never leaves the app", async ({ page, cloud }) => {
    const who = person();
    const made = await page.request.post(`${cloud.origin}/api/users`, { data: who });
    expect(made.status()).toBe(201);
    for (const next of [
      "//evil.example/app",
      "https://evil.example/app",
      "/\\evil.example",
      "/app/../evil",
      "javascript:alert(1)",
    ]) {
      await page.goto(`${cloud.origin}/app/login?next=${encodeURIComponent(next)}`);
      await expect(page).toHaveURL(`${cloud.origin}/app`);
    }
  });

  test("the top bar's Sign in link comes back to the page", async ({ page, cloud }) => {
    const back = `${cloud.origin}/app/login?next=${encodeURIComponent("/app/dashboards?owner=0")}`;
    // The Dashboards hub sends a signed-out visitor to sign in itself.
    await page.goto(`${cloud.origin}/app/dashboards?owner=0`);
    await expect(page).toHaveURL(back);
    // On the sign-in page, the link keeps where it was going.
    await page.getByRole("link", { name: "Sign in", exact: true }).click();
    await expect(page).toHaveURL(back);
  });
});

test("without SAML, the single sign-on page says so instead of asking for a link", async ({
  page,
}) => {
  const app = await cloudApp({ args: ["--sso-providers"] });
  try {
    await page.goto(`${app.origin}/app/sso#key=${"0".repeat(32)}`);
    await expect(
      page.getByText("This server does not offer organization single sign-on."),
    ).toBeVisible();
    await expect(page.getByLabel("Your organization's sign-in link")).toHaveCount(0);
  } finally {
    await app.stop();
  }
});

test("too many logins from one network are refused inline", async ({ page }) => {
  const app = await cloudApp({ args: ["--logins-per-client-per-minute", "1"] });
  try {
    await page.goto(`${app.origin}/app/login`);
    await fillPassword(page, "nobody_here", "wrong password");
    await expect(page.getByRole("alert")).toHaveText("Invalid username, email, or password.");
    await fillPassword(page, "nobody_here", "wrong password");
    await expect(page.getByRole("alert")).toHaveText(
      "Too many logins from your network. Try again in a minute.",
    );
  } finally {
    await app.stop();
  }
});

for (const [name, viewport] of Object.entries(VIEWPORTS)) {
  test(`${name}: sign-in pages fit and pass axe in both themes`, async ({ page, auth }) => {
    await page.setViewportSize(viewport);
    for (const path of [
      "/app/login",
      "/app/signup",
      "/app/confirm-email",
      "/app/reset-password",
      "/app/login-link",
    ]) {
      await page.goto(`${auth.origin}${path}`);
      await expect(page.locator("main h1")).toBeVisible();
      for (const theme of ["light", "dark"] as const) {
        await page.evaluate((each) => {
          document.documentElement.dataset.theme = each;
        }, theme);
        await expectNoHorizontalOverflow(page);
        await expectAccessible(page);
      }
    }
  });
}
