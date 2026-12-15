import type { Page } from "@playwright/test";

import { type AuthApp, expect, linkIn, person, signedIn, test } from "./accounts";
import { skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const SECURITY = "/app/account/security";

async function chooseSomeone(page: Page, email: string): Promise<void> {
  await page.getByLabel("Email", { exact: true }).fill(email);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
}

async function me(page: Page, app: AuthApp): Promise<{ username: string; email: string } | null> {
  const answer = await page.request.get(`${app.origin}/api/users/me`);
  return answer.ok() ? ((await answer.json()) as { username: string; email: string }) : null;
}

async function signOut(page: Page, app: AuthApp): Promise<void> {
  expect((await page.request.post(`${app.origin}/api/logout`)).status()).toBe(204);
}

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

test("Google: cancel shows error, sign up lands on next", async ({ page, auth }) => {
  await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
  await page.getByRole("button", { name: "Sign in with Google" }).click();
  await page.getByRole("link", { name: "Cancel and go back" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/signed-in`);
  await expect(page.getByRole("alert")).toHaveText("Google sign-in was cancelled.");

  await page.getByRole("link", { name: "Back to sign in" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
  const email = `${unique("sso_")}@example.test`;
  await page.getByRole("button", { name: "Sign in with Google" }).click();
  await chooseSomeone(page, email);
  await expect(page).toHaveURL(`${auth.origin}/app/machines`);
  const account = await me(page, auth);
  expect(account?.email).toBe(email);
  await expect(page.getByRole("button", { name: `Account: ${account?.username}` })).toBeVisible();
});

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

  await signOut(page, auth);
  await page.goto(`${auth.origin}/app/login?next=${encodeURIComponent(SECURITY)}`);
  await page.getByRole("button", { name: "Sign in with Google" }).click();
  await chooseSomeone(page, email);
  await expect(page).toHaveURL(`${auth.origin}${SECURITY}`);
  expect((await me(page, auth))?.username).toBe(who.username);

  await page.getByRole("button", { name: `Disconnect Google ${email}` }).click();
  await expect(methods).toHaveText(["Password"]);
});

test("organization single sign-on: find org from link, confirm email, then sign in", async ({
  page,
  auth,
}) => {
  const org = await samlOrg(page, auth);
  const who = person();

  await page.goto(`${auth.origin}/app/login?next=%2Fapp%2Fmachines`);
  await page.getByRole("link", { name: "Sign in with your organization's single sign-on" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/sso?next=%2Fapp%2Fmachines`);
  await page.getByLabel("Your organization's sign-in link").fill("not a link");
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page.getByRole("alert")).toContainText("That is not a single sign-on link.");

  await page.getByLabel("Your organization's sign-in link").fill(org.link);
  await page.getByRole("button", { name: "Continue" }).click();
  await page.getByRole("button", { name: `Continue to ${org.name}` }).click();
  await chooseSomeone(page, who.email);

  await expect(page).toHaveURL(`${auth.origin}/app/signed-in`);
  await expect(page.getByText(`Check ${who.email} for a link`)).toBeVisible();
  await page.goto(linkIn(await auth.mail.next(who.email, /Confirm/u)));
  await expect(page.getByText("Your email address is confirmed.")).toBeVisible();

  await page.goto(`${auth.origin}/app/sso`);
  await page.getByRole("button", { name: `Continue to ${org.name}` }).click();
  await chooseSomeone(page, who.email);
  await expect(page).toHaveURL(`${auth.origin}/app`);
  expect((await me(page, auth))?.email).toBe(who.email);
});
