import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { join, orgByApi, projectByApi, roleByApi, someoneElse } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

/** An org whose members see nothing unless a team grants it. */
async function closedOrg(page: Page, app: AuthApp): Promise<number> {
  const org = await orgByApi(page, app, unique("Org "));
  const closed = await page.request.patch(`${app.origin}/api/orgs/${org}`, {
    data: { base_permission: "none" },
  });
  expect(closed.status(), await closed.text()).toBe(200);
  return org;
}

const projectRows = (page: Page) =>
  page.getByRole("list", { name: "Projects" }).getByRole("listitem");

test("teams: create, rename, add and remove members, delete", async ({ page, auth, browser }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    await page.goto(`${auth.origin}/app/orgs/${org}/teams`);
    await expect(page.getByText("No teams yet")).toBeVisible();

    const name = unique("Team ");
    const form = page.getByRole("region", { name: "New team" });
    await form.getByLabel("Team name").fill(name);
    await form.getByRole("button", { name: "Create team" }).click();
    const team = page.getByRole("region", { name });
    await expect(team.getByText("Nobody is on this team yet.")).toBeVisible();

    // The same name again is refused.
    await form.getByLabel("Team name").fill(name);
    await form.getByRole("button", { name: "Create team" }).click();
    await expect(
      form.getByRole("alert").filter({ hasText: "The organization already has a team" }),
    ).toBeVisible();

    await team.getByLabel(`Add to ${name}`).selectOption({ label: other.who.username });
    await team.getByRole("button", { name: "Add", exact: true }).click();
    const members = page.getByRole("list", { name: `Members of ${name}` });
    await expect(members.getByRole("listitem")).toHaveCount(1);
    await expect(members.getByRole("listitem")).toContainText(other.who.username);

    const renamed = unique("Renamed ");
    await team.getByRole("button", { name: `Rename ${name}` }).click();
    await team.getByLabel("Team name").fill(renamed);
    await team.getByRole("button", { name: "Save" }).click();
    const kept = page.getByRole("region", { name: renamed });
    await expect(kept.getByRole("list", { name: `Members of ${renamed}` })).toContainText(
      other.who.username,
    );

    await kept
      .getByRole("button", { name: `Remove ${other.who.username} from ${renamed}` })
      .click();
    await expect(kept.getByText("Nobody is on this team yet.")).toBeVisible();

    // A member sees teams but cannot change them.
    await other.page.goto(`${auth.origin}/app/orgs/${org}/teams`);
    await expect(other.page.getByRole("region", { name: renamed })).toBeVisible();
    await expect(other.page.getByRole("region", { name: "New team" })).toBeHidden();
    await expect(other.page.getByRole("button", { name: `Delete ${renamed}` })).toBeHidden();

    await kept.getByRole("button", { name: `Delete ${renamed}` }).click();
    await page
      .getByRole("dialog", { name: `Delete ${renamed}?` })
      .getByRole("button", { name: "Delete team" })
      .click();
    await expect(page.getByText("No teams yet")).toBeVisible();
  } finally {
    await other.close();
  }
});

test("making a team keeps the other teams as they are", async ({ page, auth }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  for (const each of ["Alpha", "Beta"]) {
    const made = await page.request.post(`${auth.origin}/api/orgs/${org}/teams`, {
      data: { name: each },
    });
    expect(made.status(), await made.text()).toBe(201);
  }
  await page.goto(`${auth.origin}/app/orgs/${org}/teams`);
  await expect(page.getByText("Nobody is on this team yet.")).toHaveCount(2);
  const asked: string[] = [];
  page.on("request", (request) => {
    if (/\/teams\/\d+\/members$/u.test(request.url())) {
      asked.push(request.url());
    }
  });
  // An open rename in one card survives another team being made.
  const alpha = page.getByRole("region", { name: "Alpha" });
  await alpha.getByRole("button", { name: "Rename Alpha" }).click();
  await alpha.getByLabel("Team name").fill("Half typed");

  const form = page.getByRole("region", { name: "New team" });
  await form.getByLabel("Team name").fill("Gamma");
  await form.getByRole("button", { name: "Create team" }).click();
  await expect(page.getByText("Nobody is on this team yet.")).toHaveCount(3);
  await expect(alpha.getByLabel("Team name")).toHaveValue("Half typed");
  // Only the new team's members are fetched.
  expect(asked).toHaveLength(1);
});

test("granting and revoking a team's access changes what a member can see and do", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const org = await closedOrg(page, auth);
  const projectName = unique("Project ");
  const project = await projectByApi(page, auth, org, projectName);
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    const made = await page.request.post(`${auth.origin}/api/orgs/${org}/teams`, {
      data: { name: unique("Team ") },
    });
    const team = (await made.json()) as { id: number; name: string };
    const members = (await (
      await page.request.get(`${auth.origin}/api/orgs/${org}/members`)
    ).json()) as { id: number; username: string }[];
    const memberId = members.find((each) => each.username === other.who.username)?.id;
    expect(
      (
        await page.request.put(
          `${auth.origin}/api/orgs/${org}/teams/${team.id}/members/${memberId}`,
        )
      ).status(),
    ).toBe(204);

    // With no grant the member cannot see the project at all.
    await other.page.goto(`${auth.origin}/app/orgs/${org}/projects`);
    await expect(other.page.getByText("No projects you can see")).toBeVisible();

    // Owners grant access from the project's own settings.
    await page.goto(`${auth.origin}/app/projects/${project}/settings`);
    const access = page.getByLabel(`Access for ${team.name}`);
    await expect(access).toHaveValue("none");
    const granted = async (permission: string) => {
      await access.selectOption(permission);
      await expect
        .poll(async () =>
          (await page.request.get(`${auth.origin}/api/projects/${project}/teams`)).json(),
        )
        .toEqual(
          permission === "none" ? [] : [{ team: { id: team.id, name: team.name }, permission }],
        );
      await other.page.reload();
    };

    await granted("read");
    await expect(projectRows(other.page)).toHaveCount(1);
    await expect(projectRows(other.page)).toContainText("Your access: Read");

    await granted("admin");
    await expect(projectRows(other.page)).toContainText("Your access: Admin");
    await other.page.getByRole("link", { name: projectName }).click();
    await expect(other.page).toHaveURL(`${auth.origin}/app/projects/${project}`);

    await other.page.goto(`${auth.origin}/app/orgs/${org}/projects`);
    await granted("none");
    await expect(other.page.getByText("No projects you can see")).toBeVisible();
    const denied = await other.page.request.get(`${auth.origin}/api/projects/${project}`);
    expect(denied.status()).toBe(404);
  } finally {
    await other.close();
  }
});

test("an owner demoted while the projects page is open loses the new project form", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    await roleByApi(page, auth, org, other.who.username, "owner");
    await other.page.goto(`${auth.origin}/app/orgs/${org}/projects`);
    const form = other.page.getByRole("region", { name: "New project" });
    await expect(form).toBeVisible();

    await roleByApi(page, auth, org, other.who.username, "member");
    await form.getByLabel("Project name").fill(unique("Project "));
    await form.getByRole("button", { name: "Create project" }).click();
    await expect(
      other.page
        .getByRole("region", { name: "Notifications" })
        .getByText("Only owners can do that. Your role may have changed."),
    ).toBeVisible();
    await expect(other.page.getByTitle("Your role")).toHaveText("Member");
    await expect(form).toBeHidden();
  } finally {
    await other.close();
  }
});

test("projects: a reserved name is refused, and a new project opens on its setup", async ({
  page,
  auth,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  await page.goto(`${auth.origin}/app/orgs/${org}/projects`);
  await expect(page.getByText("No projects yet")).toBeVisible();
  const form = page.getByRole("region", { name: "New project" });
  await form.getByLabel("Project name").fill("unassigned");
  await form.getByRole("button", { name: "Create project" }).click();
  await expect(
    form.getByRole("alert").filter({ hasText: "The name Unassigned is reserved." }),
  ).toBeVisible();

  const name = unique("Project ");
  await form.getByLabel("Project name").fill(name);
  await form.getByRole("button", { name: "Create project" }).click();
  await expect(page).toHaveURL(new RegExp(`${auth.origin}/app/projects/\\d+$`, "u"));
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(name);

  await page.goto(`${auth.origin}/app/orgs/${org}/projects`);
  await expect(projectRows(page)).toHaveText([`${name}Your access: Admin`]);
});

for (const name of ["desktop", "phone"] as const) {
  test(`${name}: teams and projects pages fit and pass axe`, async ({ page, auth }) => {
    await page.setViewportSize(VIEWPORTS[name]);
    await signedIn(page, auth);
    const org = await orgByApi(page, auth, unique("Org "));
    for (const each of ["Alpha team", "Beta team", "Gamma team"]) {
      await page.request.post(`${auth.origin}/api/orgs/${org}/teams`, { data: { name: each } });
    }
    await projectByApi(page, auth, org, unique("A project with a long name "));
    await projectByApi(page, auth, org, "payments");
    await page.goto(`${auth.origin}/app/orgs/${org}/teams`);
    await expect(page.getByRole("region", { name: "Gamma team" })).toBeVisible();
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);
    await page.goto(`${auth.origin}/app/orgs/${org}/projects`);
    await expect(projectRows(page)).toHaveCount(2);
    await expectAccessible(page);
    await expectNoHorizontalOverflow(page);
  });
}
