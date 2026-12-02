import type { Page } from "@playwright/test";

import {
  type AuthApp,
  confirmedAccount,
  expect,
  linkIn,
  person,
  signedIn,
  test,
  totp,
  totpByApi,
} from "./accounts";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const SECURITY = "/app/account/security";

/** On the mock provider's page, signs in as someone new with this email. */
async function chooseSomeone(page: Page, email: string, fault = ""): Promise<void> {
  await page.getByLabel("Email", { exact: true }).fill(email);
  if (fault) {
    await page.getByLabel("Make it misbehave").selectOption(fault);
  }
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
}

async function me(page: Page, app: AuthApp): Promise<{ username: string; email: string } | null> {
  const answer = await page.request.get(`${app.origin}/api/users/me`);
  return answer.ok() ? ((await answer.json()) as { username: string; email: string }) : null;
}

async function signOut(page: Page, app: AuthApp): Promise<void> {
  expect((await page.request.post(`${app.origin}/api/logout`)).status()).toBe(204);
}

/** Makes an org with SAML pointed at the mock provider and returns its sign-in link. */
async function samlOrg(page: Page, app: AuthApp): Promise<{ name: string; link: string }> {
  await signedIn(page, app);
  const name = unique("Org ");
  const made = await page.request.post(`${app.origin}/api/orgs`, { data: { name } });
  expect(made.status(), await made.text()).toBe(201);
  const { id } = (await made.json()) as { id: number };
  const created = await page.request.post(`${app.origin}/api/orgs/${id}/sso`);
  expect(created.status(), await created.text()).toBe(201);
  const certificate = await (await page.request.get(`${app.idp.base}/saml/certificate.pem`)).text();
  const configured = await page.request.put(`${app.origin}/api/orgs/${id}/sso`, {
    data: {
      idp_entity_id: app.idp.entityId,
      idp_sso_url: app.idp.ssoUrl,
      certificates: [certificate],
    },
  });
  expect(configured.status(), await configured.text()).toBe(200);
  const { sign_in_url: link } = (await configured.json()) as { sign_in_url: string };
  await signOut(page, app);
  return { name, link };
}

for (const provider of ["Google", "GitHub"] as const) {
  test(`${provider}: a new person signs up and lands on next`, async ({ page, auth }) => {
    const email = `${unique("sso_")}@example.test`;
    await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
    await page.getByRole("button", { name: `Sign in with ${provider}` }).click();
    await chooseSomeone(page, email);
    await expect(page).toHaveURL(`${auth.origin}/app/machines`);
    const account = await me(page, auth);
    expect(account?.email).toBe(email);
    await expect(page.getByRole("button", { name: `Account: ${account?.username}` })).toBeVisible();
  });
}

test.describe("failed callbacks", () => {
  test("cancelling at Google says so and offers the way back", async ({ page, auth }) => {
    await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
    await page.getByRole("button", { name: "Sign in with Google" }).click();
    await page.getByRole("link", { name: "Cancel and go back" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/signed-in`);
    await expect(page.getByRole("alert")).toHaveText("Google sign-in was cancelled.");
    await expectAccessible(page);
    await page.getByRole("link", { name: "Back to sign in" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
  });

  test("an email that already has an account is refused", async ({ page, auth }) => {
    const who = await confirmedAccount(page, auth);
    await page.goto(`${auth.origin}/app/login`);
    await page.getByRole("button", { name: "Sign in with GitHub" }).click();
    await chooseSomeone(page, who.email);
    await expect(page.getByRole("alert")).toContainText(`An account already uses ${who.email}.`);
    expect(await me(page, auth)).toBeNull();
  });

  test("a provider that breaks the exchange signs nobody in", async ({ page, auth }) => {
    await page.goto(`${auth.origin}/app/login`);
    await page.getByRole("button", { name: "Sign in with Google" }).click();
    await chooseSomeone(page, `${unique("sso_")}@example.test`, "bad_code");
    await expect(page.getByRole("alert")).toHaveText(
      "The provider did not accept this sign-in. Start again.",
    );
    expect(await me(page, auth)).toBeNull();
  });

  test("going back to the finished page shows nothing from before", async ({ page, auth }) => {
    await page.goto(`${auth.origin}/app/signed-in#error=${encodeURIComponent("It broke.")}`);
    await expect(page.getByRole("alert")).toHaveText("It broke.");
    await page.getByRole("link", { name: "Back to sign in" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/login`);
    await page.goBack();
    await expect(page.getByRole("alert")).toHaveText("Signing in did not finish. Try again.");
  });

  test("a callback opened without starting here is refused", async ({ page, auth }) => {
    await page.goto(`${auth.origin}/api/sso/google/callback?code=x&state=y`);
    await expect(page).toHaveURL(`${auth.origin}/app/signed-in`);
    await expect(page.getByRole("alert")).toContainText("This browser did not start this sign-in");
  });
});

test.describe("linked accounts", () => {
  test("connect Google, sign in with it, then disconnect it", async ({ page, auth }) => {
    const who = await signedIn(page, auth);
    const email = `${unique("link_")}@example.test`;
    await page.goto(`${auth.origin}${SECURITY}`);
    const methods = page.getByRole("list", { name: "Sign-in methods" }).getByRole("listitem");
    await expect(methods).toHaveText(["Password"]);

    await page.getByRole("button", { name: "Connect Google", exact: true }).click();
    await chooseSomeone(page, email);
    await expect(page).toHaveURL(`${auth.origin}${SECURITY}`);
    await expect(page.getByText("Google is connected to your account.")).toBeVisible();
    await expect(methods).toHaveCount(2);
    await expect(methods.nth(1)).toContainText(email);
    // Already connected, so it is not offered again.
    await expect(page.getByRole("button", { name: "Connect Google", exact: true })).toBeHidden();

    await signOut(page, auth);
    await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(SECURITY)}`);
    await page.getByRole("button", { name: "Sign in with Google" }).click();
    await chooseSomeone(page, email);
    await expect(page).toHaveURL(`${auth.origin}${SECURITY}`);
    expect((await me(page, auth))?.username).toBe(who.username);

    await page.getByRole("button", { name: `Disconnect Google ${email}` }).click();
    await expect(methods).toHaveText(["Password"]);
    await expect(page.getByRole("button", { name: "Connect Google", exact: true })).toBeVisible();
  });

  test("with two-factor on, signing in with Google asks for the code", async ({ page, auth }) => {
    const who = await signedIn(page, auth);
    const email = `${unique("totp_")}@example.test`;
    const { secret } = await totpByApi(page, auth, who);
    await page.goto(`${auth.origin}${SECURITY}`);
    await page.getByRole("button", { name: "Connect Google", exact: true }).click();
    await chooseSomeone(page, email);
    await expect(page.getByText("Google is connected to your account.")).toBeVisible();

    await signOut(page, auth);
    await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
    await page.getByRole("button", { name: "Sign in with Google" }).click();
    await chooseSomeone(page, email);
    await expect(page).toHaveURL(`${auth.origin}/app/signed-in`);
    expect(await me(page, auth)).toBeNull();
    await expect(page.getByLabel("Authenticator code")).toBeFocused();
    await expectAccessible(page);
    await page.getByLabel("Authenticator code").fill(totp(secret, 5));
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page.getByRole("alert")).not.toBeEmpty();
    // Setting it up spent this step's code, so the app's next one signs in.
    await page.getByLabel("Authenticator code").fill(totp(secret, 1));
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page).toHaveURL(`${auth.origin}/app/machines`);
    expect((await me(page, auth))?.username).toBe(who.username);
  });

  test("the only way into an account cannot be disconnected", async ({ page, auth }) => {
    const email = `${unique("only_")}@example.test`;
    await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(SECURITY)}`);
    await page.getByRole("button", { name: "Sign in with GitHub" }).click();
    await chooseSomeone(page, email);
    await expect(page).toHaveURL(`${auth.origin}${SECURITY}`);

    const remove = page.getByRole("button", { name: `Disconnect GitHub ${email}` });
    await expect(remove).toHaveAttribute("aria-disabled", "true");
    await expect(page.getByText("This is the only way to sign in to your account")).toBeVisible();
    // Playwright will not click an aria-disabled button, so send the click as a page would.
    await remove.dispatchEvent("click");
    await expect(
      page.getByRole("list", { name: "Sign-in methods" }).getByRole("listitem"),
    ).toHaveCount(1);
    expect(await me(page, auth)).not.toBeNull();
  });
});

test.describe("organization single sign-on", () => {
  test("find the org from its link, confirm the email, then sign in", async ({ page, auth }) => {
    const org = await samlOrg(page, auth);
    const who = person();

    await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
    await page
      .getByRole("link", { name: "Sign in with your organization's single sign-on" })
      .click();
    await expect(page).toHaveURL(`${auth.origin}/app/sso?next=%2Fapp%2Fmachines`);
    await page.getByLabel("Your organization's sign-in link").fill("not a link");
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page.getByRole("alert")).toContainText("That is not a single sign-on link.");
    await page.getByLabel("Your organization's sign-in link").fill(org.link);
    await page.getByRole("button", { name: "Continue" }).click();
    await expectAccessible(page);
    await page.getByRole("button", { name: `Continue to ${org.name}` }).click();
    await chooseSomeone(page, who.email);

    // A new SAML account confirms its email before it can sign in.
    await expect(page).toHaveURL(`${auth.origin}/app/signed-in`);
    await expect(page.getByText(`Check ${who.email} for a link`)).toBeVisible();
    await page.goto(linkIn(await auth.mail.next(who.email, /Confirm/u)));
    await expect(page.getByText("Your email address is confirmed.")).toBeVisible();

    // Without the link, the page remembers the org from last time.
    await page.goto(`${auth.origin}/app/sso`);
    await page.getByRole("button", { name: `Continue to ${org.name}` }).click();
    await chooseSomeone(page, who.email);
    await expect(page).toHaveURL(`${auth.origin}/app`);
    expect((await me(page, auth))?.email).toBe(who.email);
  });

  test("an unsigned answer from the provider is refused", async ({ page, auth }) => {
    const org = await samlOrg(page, auth);
    // The org's link works by itself, and leaves the address bar without its key.
    await page.goto(org.link);
    await expect(page).toHaveURL(`${auth.origin}/app/sso`);
    await page.getByRole("button", { name: `Continue to ${org.name}` }).click();
    await chooseSomeone(page, `${unique("saml_")}@example.test`, "unsigned");
    await expect(page).toHaveURL(`${auth.origin}/app/signed-in`);
    await expect(page.getByRole("alert")).not.toBeEmpty();
    expect(await me(page, auth)).toBeNull();
  });

  test("a link to an org that does not exist says so", async ({ page, auth }) => {
    await page.goto(`${auth.origin}/app/sso#key=${"0".repeat(32)}`);
    await expect(page.getByRole("alert")).toContainText("That single sign-on link does not work.");
    await expect(page.getByLabel("Your organization's sign-in link")).toBeVisible();
  });
});

for (const name of ["desktop", "phone"] as const) {
  test(`${name}: sign-in methods and SSO pages fit and pass axe`, async ({ page, auth }) => {
    await page.setViewportSize(VIEWPORTS[name]);
    await page.goto(`${auth.origin}/app/sso`);
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);
    await page.goto(`${auth.origin}/app/signed-in#error=${encodeURIComponent("It broke.")}`);
    await expect(page.getByRole("alert")).toHaveText("It broke.");
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);
    await signedIn(page, auth);
    await page.goto(`${auth.origin}${SECURITY}`);
    await expect(page.getByRole("list", { name: "Sign-in methods" })).toBeVisible();
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);
  });
}
