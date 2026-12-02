import type { Page } from "@playwright/test";

import { type AuthApp, expect, type Person, signedIn, test, totp } from "./accounts";
import { expectAccessible, expectNoHorizontalOverflow, skipServices, VIEWPORTS } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const SECURITY = "/app/account/security";

/**
 * Gives the page a platform authenticator that always says yes, through Chromium's DevTools
 * protocol. Firefox has nothing Playwright can drive for this.
 */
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
  const out = await page.request.post(`${app.origin}/api/logout`);
  expect(out.status()).toBe(204);
}

async function fillPassword(page: Page, who: Person): Promise<void> {
  await page.getByLabel("Username or email").fill(who.username);
  await page.getByLabel("Password", { exact: true }).fill(who.password);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
}

/** Turns on TOTP through the API and returns the secret and the recovery codes. */
async function totpByApi(page: Page, app: AuthApp, who: Person) {
  const started = await page.request.post(`${app.origin}/api/users/me/totp`, {
    data: { password: who.password },
  });
  expect(started.status(), await started.text()).toBe(200);
  const { secret } = (await started.json()) as { secret: string };
  const confirmed = await page.request.post(`${app.origin}/api/users/me/totp/confirm`, {
    data: { code: totp(secret) },
  });
  expect(confirmed.status(), await confirmed.text()).toBe(200);
  const { recovery_codes: codes } = (await confirmed.json()) as { recovery_codes: string[] };
  return { secret, codes };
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
    // A new session counts as having just typed the password, so no dialog asks for it.
    await page.getByRole("button", { name: "Add a passkey" }).click();
    await expect(passkeyRows(page)).toHaveCount(1);
    await expect(passkeyRows(page)).toContainText("never used");
    await expectAccessible(page);

    await signOut(page, auth);
    await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(SECURITY)}`);
    await page.getByRole("button", { name: "Sign in with a passkey" }).click();
    await expect(page).toHaveURL(`${auth.origin}${SECURITY}`);
    await expect(passkeyRows(page)).toContainText("last used");

    await page.getByRole("button", { name: /^Remove passkey/u }).click();
    await expect(page.getByText("No passkeys yet")).toBeVisible();

    // The authenticator still holds the credential, but services no longer knows it.
    await signOut(page, auth);
    await page.goto(`${auth.origin}/app/login`);
    await page.getByRole("button", { name: "Sign in with a passkey" }).click();
    await expect(page.getByRole("alert").first()).not.toBeEmpty();
    expect((await page.request.get(`${auth.origin}/api/users/me`)).status()).toBe(401);
  });
});

test.describe("two-factor authentication", () => {
  test("turn it on, then sign in with a code; a wrong code is refused", async ({ page, auth }) => {
    const who = await signedIn(page, auth);
    await page.goto(`${auth.origin}${SECURITY}`);
    await page.getByRole("button", { name: "Turn on two-factor" }).click();
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByRole("button", { name: "Continue" }).click();

    await expect(
      page.getByRole("img", { name: "QR code for your authenticator app" }),
    ).toBeVisible();
    const secret = (await page.locator("code").textContent()) ?? "";
    expect(secret).toMatch(/^[A-Z2-7]{32}$/u);
    await expectAccessible(page);
    await page.getByLabel("Code from the app").fill(totp(secret, 5));
    await page.getByRole("button", { name: "Turn on" }).click();
    await expect(page.getByRole("alert")).toContainText("Code is wrong.");
    await page.getByLabel("Code from the app").fill(totp(secret));
    await page.getByRole("button", { name: "Turn on" }).click();

    await expect(page.getByText("Two-factor authentication is on.")).toBeVisible();
    await expect(
      page.getByRole("list", { name: "Recovery codes" }).getByRole("listitem"),
    ).toHaveCount(10);
    await page.getByRole("button", { name: "I saved them" }).click();
    await expect(page.getByRole("button", { name: "Turn off two-factor" })).toBeVisible();

    await signOut(page, auth);
    await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(SECURITY)}`);
    await fillPassword(page, who);
    await page.getByLabel("Authenticator code").fill(totp(secret, 5));
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page.getByRole("alert")).not.toBeEmpty();
    // The setup spent this step's code, so the app's next one signs in.
    await page.getByLabel("Authenticator code").fill(totp(secret, 1));
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page).toHaveURL(`${auth.origin}${SECURITY}`);
  });

  test("a recovery code signs in once", async ({ page, auth }) => {
    const who = await signedIn(page, auth);
    const { codes } = await totpByApi(page, auth, who);
    const code = codes[0] ?? "";

    for (const attempt of ["works", "spent"]) {
      await signOut(page, auth);
      await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
      await fillPassword(page, who);
      await page.getByRole("button", { name: "Use a recovery code" }).click();
      await page.getByLabel("Recovery code").fill(code);
      await page.getByRole("button", { name: "Continue" }).click();
      if (attempt === "works") {
        await expect(page).toHaveURL(`${auth.origin}/app/machines`);
      } else {
        await expect(page.getByRole("alert")).not.toBeEmpty();
        await expect(page).toHaveURL(/\/app\/login/u);
      }
    }
  });

  test("make new recovery codes, then turn it off with one", async ({ page, auth }) => {
    const who = await signedIn(page, auth);
    const { secret, codes } = await totpByApi(page, auth, who);
    await page.goto(`${auth.origin}${SECURITY}`);

    await page.getByRole("button", { name: "Make new recovery codes" }).click();
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByLabel("Authenticator or recovery code").fill(totp(secret, 1));
    await page.getByRole("button", { name: "Make new codes" }).click();
    const listed = page.getByRole("list", { name: "Recovery codes" }).getByRole("listitem");
    await expect(listed).toHaveCount(10);
    const fresh = await listed.allTextContents();
    expect(fresh).not.toContain(codes[0]);
    await page.getByRole("button", { name: "I saved them" }).click();

    // The old codes stopped working.
    await page.getByRole("button", { name: "Turn off two-factor" }).click();
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByLabel("Authenticator or recovery code").fill(codes[1] ?? "");
    await page.getByRole("button", { name: "Turn off", exact: true }).click();
    await expect(page.getByRole("alert")).toContainText("Code is wrong.");

    await page.getByLabel("Authenticator or recovery code").fill(fresh[0] ?? "");
    await page.getByRole("button", { name: "Turn off", exact: true }).click();
    await expect(page.getByRole("button", { name: "Turn on two-factor" })).toBeVisible();
  });
});

test("signed out, the security page sends you to sign in and back", async ({ page, auth }) => {
  await page.goto(`${auth.origin}${SECURITY}`);
  await expect(page).toHaveURL(`${auth.origin}/app/login?next=${encodeURIComponent(SECURITY)}`);
});

for (const name of ["desktop", "phone"] as const) {
  test(`${name}: the security page fits and passes axe in both themes`, async ({ page, auth }) => {
    await page.setViewportSize(VIEWPORTS[name]);
    const who = await signedIn(page, auth);
    await page.goto(`${auth.origin}${SECURITY}`);
    await page.getByRole("button", { name: "Turn on two-factor" }).click();
    await page.getByLabel("Password", { exact: true }).fill(who.password);
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page.getByRole("img", { name: /QR code/u })).toBeVisible();
    for (const theme of ["light", "dark"]) {
      await page.evaluate((value) => {
        document.documentElement.dataset.theme = value;
      }, theme);
      await expectAccessible(page);
      await expectNoHorizontalOverflow(page);
    }
  });
}
