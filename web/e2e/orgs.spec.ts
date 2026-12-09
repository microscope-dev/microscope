import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { inviteByUi, join, makeOrg, orgLink, someoneElse } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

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
  await expect(orgLink(page, name)).toContainText("Owner");
  await expect(memberRows(page)).toHaveCount(1);
  await expect(memberRows(page)).toContainText("(you)");

  const other = await someoneElse(browser, auth);
  try {
    await inviteByUi(page, other.who.username, "Member");

    // Waiting invitations come first, with a count in the sidebar.
    await other.page.goto(`${auth.origin}/app/orgs`);
    await expect(other.page).toHaveURL(`${auth.origin}/app/orgs/invitations`);
    await expect(orgLink(other.page, "Invitations")).toContainText("1");
    await expect(other.page.getByRole("list", { name: "Invitations" })).toContainText(name);
    await other.page.getByRole("button", { name: `Join ${name}` }).click();
    await expect(other.page).toHaveURL(`${auth.origin}/app/orgs/${id}`);
    await expect(orgLink(other.page, name)).toContainText("Member");
    await expect(orgLink(other.page, "Invitations")).toBeHidden();

    // The owner sees them join and the invitation go.
    await page.reload();
    await expect(memberRows(page)).toHaveCount(2);
    await expect(page.getByText("No invitations are waiting.")).toBeVisible();

    // Make them an owner; their page shows owner controls after a reload.
    await page.getByLabel(`Role for ${other.who.username}`).selectOption("owner");
    await expect
      .poll(async () => {
        const answer = await page.request.get(`${auth.origin}/api/orgs/${id}/members`);
        const members = (await answer.json()) as { username: string; role: string }[];
        return members.find((each) => each.username === other.who.username)?.role;
      })
      .toBe("owner");
    await other.page.reload();
    await expect(orgLink(other.page, name)).toContainText("Owner");
    await expect(other.page.getByRole("region", { name: "Invitations" })).toBeVisible();

    // And back to member.
    const demoted = page.waitForResponse(
      (answer) => answer.request().method() === "PATCH" && answer.url().includes("/members/"),
    );
    await page.getByLabel(`Role for ${other.who.username}`).selectOption("member");
    expect((await demoted).status()).toBe(200);
    await other.page.reload();
    await expect(orgLink(other.page, name)).toContainText("Member");
    await expect(other.page.getByRole("region", { name: "Invitations" })).toBeHidden();
  } finally {
    await other.close();
  }
});

test("changing a role from the keyboard keeps focus on that select", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const id = await makeOrg(page, auth, unique("Org "));
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, id, other.who.username);
    await page.reload();
    const role = page.getByLabel(`Role for ${other.who.username}`);
    // Marks this element, so a row drawn again in its place shows up.
    await role.evaluate((element) => {
      element.dataset.first = "";
    });
    await role.focus();
    const saved = page.waitForResponse(
      (answer) => answer.request().method() === "PATCH" && answer.url().includes("/members/"),
    );
    await role.press("ArrowDown");
    expect((await saved).status()).toBe(200);
    await expect(role).toHaveValue("owner");
    await expect(role).toBeEnabled();
    await expect(role).toHaveAttribute("data-first", "");
    await expect(role).toBeFocused();
  } finally {
    await other.close();
  }
});

test("someone removed while the org is open is told they are no longer in it", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const name = unique("Org ");
  const id = await makeOrg(page, auth, name);
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, id, other.who.username);
    await other.page.goto(`${auth.origin}/app/orgs/${id}/settings`);
    const leave = other.page.getByRole("button", { name: "Leave organization" });
    await expect(leave).toBeVisible();

    await page.reload();
    const removed = page.waitForResponse(
      (answer) => answer.request().method() === "DELETE" && answer.url().includes("/members/"),
    );
    await page.getByRole("button", { name: `Remove ${other.who.username}` }).click();
    expect((await removed).status()).toBe(204);

    // services answers 404 for an org they are not in, and the page catches up.
    await leave.click();
    await other.page
      .getByRole("dialog", { name: `Leave ${name}?` })
      .getByRole("button", { name: "Leave" })
      .click();
    await expect(other.page.getByText("You are not in this organization")).toBeVisible();
    await expect(orgLink(other.page, name)).toBeHidden();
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
    await expect(other.page.getByText("You are not in any organization")).toBeVisible();

    await page.reload();
    await expect(memberRows(page)).toHaveCount(1);
  } finally {
    await other.close();
  }
});

test("a refused choice puts the select back", async ({ page, auth }) => {
  await signedIn(page, auth);
  const id = await makeOrg(page, auth, unique("Org "));
  await page.goto(`${auth.origin}/app/orgs/${id}/settings`);
  const base = page.getByRole("combobox", { name: "Base permission" });
  await expect(base).toHaveValue("read");
  await page.route(`**/api/orgs/${id}`, (route) =>
    route.request().method() === "PATCH"
      ? route.fulfill({ status: 500, body: "" })
      : route.fallback(),
  );
  await base.selectOption("write");
  await expect(
    page.getByRole("alert").filter({ hasText: "The server had a problem." }),
  ).toBeVisible();
  await expect(base).toHaveValue("read");
});

test("a declined invitation goes away for both sides", async ({ page, auth, browser }) => {
  await signedIn(page, auth);
  const name = unique("Org ");
  await makeOrg(page, auth, name);
  const other = await someoneElse(browser, auth);
  try {
    await inviteByUi(page, other.who.username, "Owner");
    await other.page.goto(`${auth.origin}/app/orgs/invitations`);
    await other.page.getByRole("button", { name: `Decline ${name}` }).click();
    await expect(other.page).toHaveURL(`${auth.origin}/app/orgs`);
    await expect(other.page.getByText("You are not in any organization")).toBeVisible();
    await page.reload();
    await expect(page.getByText("No invitations are waiting.")).toBeVisible();
    await expect(memberRows(page)).toHaveCount(1);
  } finally {
    await other.close();
  }
});

test("declining while joining sends nothing more", async ({ page, auth, browser }) => {
  await signedIn(page, auth);
  const name = unique("Org ");
  await makeOrg(page, auth, name);
  const other = await someoneElse(browser, auth);
  try {
    await inviteByUi(page, other.who.username, "Member");
    await other.page.goto(`${auth.origin}/app/orgs/invitations`);
    // Holds the join so it is still in flight when Decline is pressed.
    let release: () => void = () => {
      throw new Error("the join was never sent");
    };
    const held = new Promise<void>((done) => {
      release = done;
    });
    const sent: string[] = [];
    await other.page.route("**/api/invitations/*/*", async (route) => {
      sent.push(route.request().url());
      if (route.request().url().endsWith("/accept")) {
        await held;
      }
      await route.continue();
    });
    await other.page.getByRole("button", { name: `Join ${name}` }).click();
    await expect.poll(() => sent.length).toBe(1);
    // It is only marked disabled, so a click still lands; force it like a person would.
    await other.page.getByRole("button", { name: `Decline ${name}` }).click({ force: true });
    release();
    await expect(other.page.getByRole("heading", { level: 1 })).toHaveText(name);
    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatch(/\/accept$/u);
  } finally {
    await other.close();
  }
});

test("inviting someone who does not exist says so in the form", async ({ page, auth }) => {
  await signedIn(page, auth);
  await makeOrg(page, auth, unique("Org "));
  const form = page.getByRole("region", { name: "Invitations" });
  await form.getByLabel("Username").fill(unique("nobody_"));
  await form.getByRole("button", { name: "Invite" }).click();
  await expect(form.getByRole("alert").filter({ hasText: "No such user." })).toBeVisible();
  // That is about the form, so nothing claims the page is out of date.
  await expect(notified(page, "The page was out of date.")).toHaveCount(0);
});

test("the only owner cannot be demoted or leave", async ({ page, auth }) => {
  const me = await signedIn(page, auth);
  const id = await makeOrg(page, auth, unique("Org "));
  await expect(page.getByLabel(`Role for ${me.username}`)).toHaveAttribute("aria-disabled", "true");
  await expect(page.getByText("The only owner")).toBeVisible();
  await page.goto(`${auth.origin}/app/orgs/${id}/settings`);
  await expect(page.getByText("You are the only owner.")).toBeVisible();
  await expect(page.getByRole("button", { name: "Leave organization" })).toBeHidden();
});

test("a member sees no owner controls, and a 403 from a stale page is handled", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const name = unique("Org ");
  const id = await makeOrg(page, auth, name);
  const other = await someoneElse(browser, auth);
  try {
    // They join as an owner and open the settings page with owner controls on it.
    await inviteByUi(page, other.who.username, "Owner");
    expect(
      (await other.page.request.post(`${auth.origin}/api/invitations/${id}/accept`)).ok(),
    ).toBe(true);
    await other.page.goto(`${auth.origin}/app/orgs/${id}/settings`);
    const general = other.page.getByRole("region", { name: "General" });
    await expect(general.getByRole("button", { name: "Save" })).toBeVisible();

    // Meanwhile they are made a member, so their page is now out of date.
    await page.reload();
    await page.getByLabel(`Role for ${other.who.username}`).selectOption("member");
    await expect
      .poll(async () => {
        const answer = await other.page.request.get(`${auth.origin}/api/orgs/${id}`);
        return ((await answer.json()) as { role: string }).role;
      })
      .toBe("member");
    await expect(orgLink(other.page, name)).toContainText("Owner");

    await general.getByLabel("Organization name").fill("Taken over");
    await general.getByRole("button", { name: "Save" }).click();
    // The form goes away with the reload, so the reason stays in a notification.
    await expect(
      notified(other.page, "Only owners can do that. Your role may have changed."),
    ).toBeVisible();
    // The page reloads the org and hides what they can no longer do.
    await expect(orgLink(other.page, name)).toContainText("Member");
    await expect(other.page.getByText("Only owners can rename the organization.")).toBeVisible();
    await expect(other.page.getByRole("combobox", { name: "Base permission" })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
    await expect(other.page.getByRole("button", { name: "Delete organization" })).toBeHidden();

    // The members page offers them no changes.
    await other.page.goto(`${auth.origin}/app/orgs/${id}`);
    await expect(other.page.getByText("Only owners can invite people")).toBeVisible();
    await expect(other.page.getByRole("region", { name: "Invitations" })).toBeHidden();
    await expect(other.page.getByRole("combobox")).toHaveCount(0);
    await expect(other.page.getByRole("button", { name: /^Remove /u })).toHaveCount(0);

    // services refuses owner-only calls from them outright.
    const denied = await other.page.request.patch(`${auth.origin}/api/orgs/${id}`, {
      data: { name: "Taken over" },
    });
    expect(denied.status()).toBe(403);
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
  await expect(orgLink(page, renamed)).toBeVisible();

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
  await page.goto(`${auth.origin}/app/orgs/${id}`);
  await expect(page.getByText("You are not in this organization")).toBeVisible();
});

test("signed out, an org page sends you to sign in and back", async ({ page, auth }) => {
  await page.goto(`${auth.origin}/app/orgs`);
  await expect(page).toHaveURL(`${auth.origin}/app/login?next=%2Fapp%2Forgs`);
});

for (const name of ["desktop", "phone"] as const) {
  test(`${name}: org pages fit and pass axe`, async ({ page, auth, browser }) => {
    await page.setViewportSize(VIEWPORTS[name]);
    await signedIn(page, auth);
    const other = await someoneElse(browser, auth);
    try {
      const orgName = unique("A rather long organization name ");
      const id = await makeOrg(page, auth, orgName);
      await inviteByUi(page, other.who.username, "Member");
      await expectAccessible(page);
      await expectNoHorizontalOverflow(page);

      await other.page.setViewportSize(VIEWPORTS[name]);
      await other.page.goto(`${auth.origin}/app/orgs`);
      await expect(other.page.getByRole("list", { name: "Invitations" })).toBeVisible();
      await expectAccessible(other.page);
      await expectNoHorizontalOverflow(other.page);

      await page.goto(`${auth.origin}/app/orgs/${id}/settings`);
      await expect(page.getByRole("combobox", { name: "Base permission" })).toBeVisible();
      await expectAccessible(page);
      await expectNoHorizontalOverflow(page);
      await page.getByRole("button", { name: "Delete organization" }).click();
      await expect(page.getByRole("dialog", { name: `Delete ${orgName}?` })).toBeVisible();
      await expectAccessible(page);
      await expectNoHorizontalOverflow(page);
    } finally {
      await other.close();
    }
  });
}
