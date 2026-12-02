import type { Page } from "@playwright/test";

import { type AuthApp, expect, linkIn, person, signedIn, test } from "./accounts";
import { join, orgByApi, someoneElse } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

/** On the mock provider's page, signs in as this email. */
async function chooseSomeone(page: Page, email: string): Promise<void> {
  await page.getByLabel("Email", { exact: true }).fill(email);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
}

/** The mock provider's metadata, pointed at the address services accepts for it. */
async function idpMetadata(page: Page, app: AuthApp): Promise<string> {
  const xml = await (await page.request.get(`${app.idp.base}/saml/metadata`)).text();
  expect(xml).toContain(`${app.idp.base}/saml/sso`);
  return xml.replace(`${app.idp.base}/saml/sso`, app.idp.ssoUrl);
}

const ssoPage = (app: AuthApp, org: number) => `${app.origin}/app/orgs/${org}/sso`;

test("configure SAML from metadata, then a new person signs in and joins the org", async ({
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
  await expect(page.getByLabel("ACS URL", { exact: true })).toContainText(
    `${auth.origin}/api/sso/saml/`,
  );

  await page.getByLabel("Metadata XML").fill(await idpMetadata(page, auth));
  await page.getByRole("button", { name: "Save" }).click();
  await expect(page.getByText(`On, with ${auth.idp.entityId}.`)).toBeVisible();
  const link = (await page.getByLabel("Sign-in link", { exact: true }).textContent()) ?? "";
  expect(link).toMatch(/\/app\/sso#key=[0-9a-f]{32}$/u);

  // A reload shows the saved provider.
  await page.reload();
  await expect(page.getByText(`On, with ${auth.idp.entityId}.`)).toBeVisible();

  // Plain http on another host has no clipboard; copying says so instead of failing silently.
  await page.evaluate(() => {
    Object.defineProperty(navigator, "clipboard", { value: undefined, configurable: true });
  });
  await page.getByRole("button", { name: "Copy Sign-in link" }).click();
  await expect(page.getByText("Could not copy the Sign-in link.")).toBeVisible();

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

    // Signing in through the org's link made them a member.
    await visitor.goto(`${auth.origin}/app/orgs`);
    await expect(visitor.getByRole("list", { name: "Your organizations" })).toContainText(name);
    await page.goto(`${auth.origin}/app/orgs/${org}`);
    await expect(page.getByRole("list", { name: "Members" }).getByRole("listitem")).toHaveCount(2);
  } finally {
    await context.close();
  }
});

test("bad metadata and bad certificates are refused with a reason", async ({ page, auth }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  await page.goto(ssoPage(auth, org));
  await page.getByRole("button", { name: "Set up SAML" }).click();
  const metadata = page.getByLabel("Metadata XML");
  const save = page.getByRole("button", { name: "Save" });
  const alert = page.getByRole("region", { name: "Your identity provider" }).getByRole("alert");

  await metadata.fill("<md:EntityDescriptor");
  await save.click();
  await expect(alert).toHaveText("That is not well-formed XML.");

  await metadata.fill("<html><body>Sign in</body></html>");
  await save.click();
  await expect(alert).toHaveText("That XML is not SAML metadata: it has no EntityDescriptor.");

  // Well-formed metadata whose certificate is not one: services refuses it.
  const good = await idpMetadata(page, auth);
  const broken = good.replace(
    /<ds:X509Certificate>[^<]+<\/ds:X509Certificate>/u,
    "<ds:X509Certificate>bm90IGEgY2VydGlmaWNhdGU=</ds:X509Certificate>",
  );
  await metadata.fill(broken);
  await save.click();
  await expect(alert).toHaveText("A certificate is not a valid X.509 certificate.");

  // By hand, a plain http URL that is not this machine is refused.
  await page.getByRole("button", { name: "Enter the details by hand" }).click();
  await page.getByLabel("Provider entity ID").fill(auth.idp.entityId);
  await page.getByLabel("Sign-in URL").fill("http://idp.example/sso");
  await page.getByLabel("Signing certificate", { exact: true }).fill("x");
  await save.click();
  await expect(alert).toHaveText("The SSO URL must be an https:// URL.");

  // Nothing was saved along the way.
  await page.reload();
  await expect(page.getByText("Not set up yet.")).toBeVisible();
  const saved = (await (await page.request.get(`${auth.origin}/api/orgs/${org}/sso`)).json()) as {
    idp: unknown;
  };
  expect(saved.idp).toBeNull();
});

/** A second, unrelated certificate, as during an identity provider's key rotation. */
const ROTATED = `-----BEGIN CERTIFICATE-----
MIIBqTCCAU+gAwIBAgIUDa4QeChYBClX2zloPyDvOXQvPrQwCgYIKoZIzj0EAwIw
KTEnMCUGA1UEAwweTWljcm9zY29wZSBTQU1MIHRlc3QgRUNEU0Ega2V5MCAXDTI2
MTEwMzE0MzczOFoYDzIxMjYxMDEwMTQzNzM4WjApMScwJQYDVQQDDB5NaWNyb3Nj
b3BlIFNBTUwgdGVzdCBFQ0RTQSBrZXkwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNC
AATTcXlqrGDm9jI3ONOVSQTnwkoFEBVaA8kVCv9kCJaSqcyWqyDnbk0Dbv5xZQBh
mmK0gxCTvjD0c5f8G6YpdgSZo1MwUTAdBgNVHQ4EFgQUDWpXNhcD+CMgGir7vc0b
PRONoY8wHwYDVR0jBBgwFoAUDWpXNhcD+CMgGir7vc0bPRONoY8wDwYDVR0TAQH/
BAUwAwEB/zAKBggqhkjOPQQDAgNIADBFAiBzpm3NZk/+lUZIWgithz5PazoAsdC4
wTQO0HBiFwpt4AIhAPO6Vn+DNPJvpMPUdYvjCOG7/vWJtFOlHC7BV81qeJvP
-----END CERTIFICATE-----
`;

test("editing by hand keeps both certificates while the provider rotates", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  expect((await page.request.post(`${auth.origin}/api/orgs/${org}/sso`)).status()).toBe(201);
  const current = await (await page.request.get(`${auth.idp.base}/saml/certificate.pem`)).text();
  const configured = await page.request.put(`${auth.origin}/api/orgs/${org}/sso`, {
    data: {
      idp_entity_id: auth.idp.entityId,
      idp_sso_url: auth.idp.ssoUrl,
      certificates: [current, ROTATED],
    },
  });
  expect(configured.status(), await configured.text()).toBe(200);

  await page.goto(ssoPage(auth, org));
  await page.getByRole("button", { name: "Enter the details by hand" }).click();
  await expect(page.getByLabel("Second signing certificate")).toHaveValue(/BEGIN CERTIFICATE/u);
  const saved = page.waitForResponse(
    (answer) => answer.request().method() === "PUT" && answer.url().endsWith(`/orgs/${org}/sso`),
  );
  await page.getByRole("button", { name: "Save" }).click();
  expect((await saved).status()).toBe(200);
  const after = (await (await page.request.get(`${auth.origin}/api/orgs/${org}/sso`)).json()) as {
    idp: { certificates: string[] };
  };
  expect(after.idp.certificates).toHaveLength(2);

  // Rotation done: clearing the second box keeps just the first.
  await page.getByLabel("Second signing certificate").fill("");
  await page.getByRole("button", { name: "Save" }).click();
  await expect
    .poll(async () => {
      const answer = await page.request.get(`${auth.origin}/api/orgs/${org}/sso`);
      return ((await answer.json()) as { idp: { certificates: string[] } }).idp.certificates.length;
    })
    .toBe(1);
});

test("turning SAML off stops its link working", async ({ page, auth, browser }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  await page.goto(ssoPage(auth, org));
  await page.getByRole("button", { name: "Set up SAML" }).click();
  await page.getByLabel("Metadata XML").fill(await idpMetadata(page, auth));
  await page.getByRole("button", { name: "Save" }).click();
  const link = (await page.getByLabel("Sign-in link", { exact: true }).textContent()) ?? "";

  await page.getByRole("button", { name: "Turn off single sign-on" }).click();
  await page.getByRole("button", { name: "Turn it off" }).click();
  await expect(page.getByRole("button", { name: "Set up SAML" })).toBeVisible();
  // Someone signed out opens it; signed-in visitors are sent on before the link is read.
  const stranger = await browser.newPage();
  try {
    await stranger.goto(link);
    await expect(stranger.getByRole("alert")).toContainText(
      "That single sign-on link does not work.",
    );
  } finally {
    await stranger.close();
  }
});

test("a member gets no SSO tab, and services refuses them", async ({ page, auth, browser }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    await other.page.goto(`${auth.origin}/app/orgs/${org}`);
    await expect(other.page.getByRole("link", { name: "Members" })).toBeVisible();
    await expect(other.page.getByRole("link", { name: "Single sign-on" })).toBeHidden();
    await other.page.goto(ssoPage(auth, org));
    await expect(other.page.getByText("Only owners can set up single sign-on")).toBeVisible();
    const denied = await other.page.request.post(`${auth.origin}/api/orgs/${org}/sso`);
    expect(denied.status()).toBe(403);
  } finally {
    await other.close();
  }
});

for (const name of ["desktop", "phone"] as const) {
  test(`${name}: the SSO page fits and passes axe`, async ({ page, auth }) => {
    await page.setViewportSize(VIEWPORTS[name]);
    await signedIn(page, auth);
    const org = await orgByApi(page, auth, unique("Org "));
    await page.goto(ssoPage(auth, org));
    await page.getByRole("button", { name: "Set up SAML" }).click();
    await expect(page.getByLabel("Metadata XML")).toBeVisible();
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);
    await page.getByLabel("Metadata XML").fill(await idpMetadata(page, auth));
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByText(`On, with ${auth.idp.entityId}.`)).toBeVisible();
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);
  });
}
