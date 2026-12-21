import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { inviteByUi, join, makeOrg, roleBadge, someoneElse } from "./orgs";
import { skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

const memberRows = (page: Page) =>
  page.getByRole("list", { name: "Members" }).getByRole("listitem");

const notified = (page: Page, text: string) =>
  page.getByRole("region", { name: "Notifications" }).getByText(text);

test("create an org, invite someone, they join, and roles change", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const name = unique("Org ");
  const id = await makeOrg(page, auth, name);
  await expect(roleBadge(page)).toHaveText("Owner");
  await expect(memberRows(page)).toHaveCount(1);

  // Inviting an unknown username reports an inline error.
  const form = page.getByRole("region", { name: "Invitations" });
  await form.getByLabel("Username").fill(unique("nobody_"));
  await form.getByRole("button", { name: "Invite" }).click();
  await expect(form.getByRole("alert").filter({ hasText: "No such user." })).toBeVisible();

  const other = await someoneElse(browser, auth);
  try {
    await inviteByUi(page, other.who.username, "Member");

    await other.page.goto(`${auth.origin}/app/orgs`);
    await expect(
      other.page.getByRole("list", { name: "Invitations" }).getByRole("listitem"),
    ).toHaveCount(1);
    await other.page.getByRole("button", { name: `Join ${name}` }).click();
    await expect(other.page).toHaveURL(`${auth.origin}/app/orgs/${id}`);
    await expect(roleBadge(other.page)).toHaveText("Member");

    await page.reload();
    await expect(memberRows(page)).toHaveCount(2);

    await page.getByLabel(`Role for ${other.who.username}`).selectOption("owner");
    await expect
      .poll(async () => {
        const answer = await page.request.get(`${auth.origin}/api/orgs/${id}/members`);
        const members = (await answer.json()) as { username: string; role: string }[];
        return members.find((each) => each.username === other.who.username)?.role;
      })
      .toBe("owner");
    await other.page.reload();
    await expect(roleBadge(other.page)).toHaveText("Owner");
    await expect(other.page.getByRole("region", { name: "Invitations" })).toBeVisible();
  } finally {
    await other.close();
  }
});

test("a member leaves after confirming", async ({ page, auth, browser }) => {
  await signedIn(page, auth);
  const name = unique("Org ");
  const id = await makeOrg(page, auth, name);
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, id, other.who.username);
    await other.page.goto(`${auth.origin}/app/orgs/${id}/settings`);
    await other.page.getByRole("button", { name: "Leave organization" }).click();
    await other.page
      .getByRole("dialog", { name: `Leave ${name}?` })
      .getByRole("button", { name: "Leave" })
      .click();
    await expect(other.page).toHaveURL(`${auth.origin}/app/orgs`);
    await expect(notified(other.page, `You left ${name}.`)).toBeVisible();

    await page.reload();
    await expect(memberRows(page)).toHaveCount(1);
  } finally {
    await other.close();
  }
});

test("an owner renames, changes the base permission, and deletes the org", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  const id = await makeOrg(page, auth, unique("Org "));
  await page.getByRole("link", { name: "Settings" }).click();
  const general = page.getByRole("region", { name: "General" });
  const name = general.getByLabel("Organization name");
  const renamed = unique("Renamed ");
  await name.fill(renamed);
  await general.getByRole("button", { name: "Save" }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(renamed);
  const trail = page.getByRole("navigation", { name: "Breadcrumb" });
  await expect(trail.getByRole("link")).toHaveText(["Organizations"]);
  const pages = page.getByRole("navigation", { name: "Organization pages" });
  await expect(pages.locator('[aria-current="page"]')).toHaveText("Settings");
  await expect(pages.getByRole("link", { name: "Members" })).toHaveAttribute(
    "href",
    `/app/orgs/${id}`,
  );

  await page.getByRole("combobox", { name: "Base permission" }).selectOption("write");
  await expect
    .poll(async () => {
      const org = (await (await page.request.get(`${auth.origin}/api/orgs/${id}`)).json()) as {
        base_permission: string;
      };
      return org.base_permission;
    })
    .toBe("write");
  await page.reload();
  await expect(page.getByRole("combobox", { name: "Base permission" })).toHaveValue("write");

  await name.fill("   ");
  await general.getByRole("button", { name: "Save" }).click();
  await expect(
    general.getByRole("alert").filter({ hasText: "Name must be 1 to 64" }),
  ).toBeVisible();

  await page.getByRole("button", { name: "Delete organization" }).click();
  const dialog = page.getByRole("dialog", { name: `Delete ${renamed}?` });
  await dialog.getByLabel(`Type ${renamed} to confirm`).fill(renamed);
  await dialog.getByRole("button", { name: "Delete for good" }).click();
  await expect(page).toHaveURL(`${auth.origin}/app/orgs`);
  await expect(notified(page, `Deleted ${renamed}.`)).toBeVisible();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Organizations");
});
