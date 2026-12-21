import type { Page } from "@playwright/test";

import { type AuthApp, expect, type Person, signedIn, test, totp } from "./accounts";
import { skipServices } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const SECURITY = "/app/account/security";

async function virtualAuthenticator(page: Page): Promise<void> {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("WebAuthn.enable");
  await cdp.send("WebAuthn.addVirtualAuthenticator", {
    options: {
      protocol: "ctap2",
      transport: "internal",
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });
}

async function signOut(page: Page, app: AuthApp): Promise<void> {
  expect((await page.request.post(`${app.origin}/api/logout`)).status()).toBe(204);
}

async function fillPassword(page: Page, who: Person): Promise<void> {
  await page.getByLabel("Username or email").fill(who.username);
  await page.getByLabel("Password", { exact: true }).fill(who.password);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
}

const passkeyRows = (page: Page) =>
  page.getByRole("list", { name: "Passkeys" }).getByRole("listitem");

test.describe("passkeys", () => {
  test.skip(
    ({ browserName }) => browserName !== "chromium",
    "only Chromium has a virtual WebAuthn authenticator Playwright can drive",
  );

  test("add a passkey, sign in with it, then remove it", async ({ page, auth }) => {
    await virtualAuthenticator(page);
    await signedIn(page, auth);

    await page.goto(`${auth.origin}${SECURITY}`);
    await expect(page.getByText("No passkeys yet")).toBeVisible();
    await page.getByRole("button", { name: "Add a passkey" }).click();
    await expect(passkeyRows(page)).toHaveCount(1);

    await signOut(page, auth);
    await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(SECURITY)}`);
    await page.getByRole("button", { name: "Sign in with a passkey" }).click();
    await expect(page).toHaveURL(`${auth.origin}${SECURITY}`);
    await expect(passkeyRows(page)).toContainText("last used");

    await page.getByRole("button", { name: /^Remove passkey/u }).click();
    await expect(page.getByText("No passkeys yet")).toBeVisible();

    await signOut(page, auth);
    await page.goto(`${auth.origin}/app/login`);
    await page.getByRole("button", { name: "Sign in with a passkey" }).click();
    await expect(page.getByRole("alert").first()).not.toBeEmpty();
  });
});

test.describe("two-factor authentication", () => {
  test("turn on two-factor, sign in with a code, and turn it off with a recovery code", async ({
    page,
    auth,
  }) => {
    const who = await signedIn(page, auth);
    await page.goto(`${auth.origin}${SECURITY}`);
    await page.getByRole("button", { name: "Turn on two-factor" }).click();
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByRole("button", { name: "Continue" }).click();

    await expect(
      page.getByRole("img", { name: "QR code for your authenticator app" }),
    ).toBeVisible();
    const section = page.getByRole("region", { name: "Two-factor authentication" });
    const secret = (await section.getByRole("code").textContent()) ?? "";
    expect(secret).toMatch(/^[A-Z2-7]{32}$/u);

    // A wrong authenticator code is refused inline.
    await page.getByLabel("Code from the app").fill(totp(secret, 5));
    await page.getByRole("button", { name: "Turn on" }).click();
    await expect(page.getByRole("alert")).toContainText("Code is wrong.");

    await page.getByLabel("Code from the app").fill(totp(secret));
    await page.getByRole("button", { name: "Turn on" }).click();
    await expect(page.getByText("Two-factor authentication is on.")).toBeVisible();
    const listed = page.getByRole("list", { name: "Recovery codes" }).getByRole("listitem");
    await expect(listed).toHaveCount(10);
    const recovery = (await listed.first().textContent()) ?? "";
    await page.getByRole("button", { name: "I saved them" }).click();

    await signOut(page, auth);
    await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(SECURITY)}`);
    await fillPassword(page, who);
    await page.getByLabel("Authenticator code").fill(totp(secret, 1));
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page).toHaveURL(`${auth.origin}${SECURITY}`);

    await page.getByRole("button", { name: "Turn off two-factor" }).click();
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByLabel("Authenticator or recovery code").fill(recovery);
    await page.getByRole("button", { name: "Turn off", exact: true }).click();
    await expect(page.getByRole("button", { name: "Turn on two-factor" })).toBeVisible();
  });
});
