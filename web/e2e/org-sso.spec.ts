import type { Page } from "@playwright/test";

import { type AuthApp, expect, linkIn, person, signedIn, test } from "./accounts";
import { orgByApi } from "./orgs";
import { skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

async function chooseSomeone(page: Page, email: string): Promise<void> {
  await page.getByLabel("Email", { exact: true }).fill(email);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
}

async function idpMetadata(page: Page, app: AuthApp): Promise<string> {
  const xml = await (await page.request.get(`${app.idp.base}/saml/metadata`)).text();
  expect(xml).toContain(`${app.idp.base}/saml/sso`);
  return xml.replace(`${app.idp.base}/saml/sso`, app.idp.ssoUrl);
}

const ssoPage = (app: AuthApp, org: number) => `${app.origin}/app/orgs/${org}/sso`;

test("configure SAML, bad metadata shows error, new person joins, and turn SAML off", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const name = unique("Org ");
  const org = await orgByApi(page, auth, name);
  await page.goto(ssoPage(auth, org));
  await page.getByRole("button", { name: "Set up SAML" }).click();
  await expect(page.getByText("Not set up yet.")).toBeVisible();

  // Bad metadata is refused inline.
  const alert = page.getByRole("region", { name: "Your identity provider" }).getByRole("alert");
  await page.getByLabel("Metadata XML").fill("<md:EntityDescriptor");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(alert).toHaveText("That is not well-formed XML.");

  await page.getByLabel("Metadata XML").fill(await idpMetadata(page, auth));
  await page.getByRole("button", { name: "Save" }).click();
  await expect(page.getByText(`On, with ${auth.idp.entityId}.`)).toBeVisible();
  const link = (await page.getByLabel("Sign-in link", { exact: true }).textContent()) ?? "";
  expect(link).toMatch(/\/app\/sso#key=[0-9a-f]{32}$/u);

  await page.reload();
  await expect(page.getByText(`On, with ${auth.idp.entityId}.`)).toBeVisible();

  const context = await browser.newContext();
  const visitor = await context.newPage();
  try {
    const who = person();
    await visitor.goto(link);
    await visitor.getByRole("button", { name: `Continue to ${name}` }).click();
    await chooseSomeone(visitor, who.email);
    await expect(visitor.getByText(`Check ${who.email} for a link`)).toBeVisible();
    await visitor.goto(linkIn(await auth.mail.next(who.email, /Confirm/u)));
    await expect(visitor.getByText("Your email address is confirmed.")).toBeVisible();

    await visitor.goto(link);
    await visitor.getByRole("button", { name: `Continue to ${name}` }).click();
    await chooseSomeone(visitor, who.email);
    await expect(visitor).toHaveURL(`${auth.origin}/app`);

    await visitor.goto(`${auth.origin}/app/orgs`);
    const mine = visitor.getByRole("list", { name: "Organizations" }).getByRole("listitem");
    await expect(mine.filter({ hasText: name })).toContainText("Member");
    await page.goto(`${auth.origin}/app/orgs/${org}`);
    await expect(page.getByRole("list", { name: "Members" }).getByRole("listitem")).toHaveCount(2);

    await page.goto(ssoPage(auth, org));
    await page.getByRole("button", { name: "Turn off single sign-on" }).click();
    await page.getByRole("button", { name: "Turn it off" }).click();
    await expect(page.getByRole("button", { name: "Set up SAML" })).toBeVisible();
  } finally {
    await context.close();
  }
});
