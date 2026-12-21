import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { join, orgByApi, projectByApi, someoneElse } from "./orgs";
import { skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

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

    // Duplicate team name surfaces an inline alert.
    await form.getByLabel("Team name").fill(name);
    await form.getByRole("button", { name: "Create team" }).click();
    await expect(
      form.getByRole("alert").filter({ hasText: "The organization already has a team" }),
    ).toBeVisible();

    await team.getByLabel(`Add to ${name}`).selectOption({ label: other.who.username });
    await team.getByRole("button", { name: "Add", exact: true }).click();
    await expect(page.getByRole("list", { name: `Members of ${name}` })).toContainText(
      other.who.username,
    );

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

test("projects: create, reserved name error, and grant team access", async ({
  page,
  auth,
  browser,
}) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Org "));
  const closed = await page.request.patch(`${auth.origin}/api/orgs/${org}`, {
    data: { base_permission: "none" },
  });
  expect(closed.status(), await closed.text()).toBe(200);

  await page.goto(`${auth.origin}/app/orgs/${org}/projects`);
  const form = page.getByRole("region", { name: "New project" });
  await form.getByLabel("Project name").fill("unassigned");
  await form.getByRole("button", { name: "Create project" }).click();
  await expect(
    form.getByRole("alert").filter({ hasText: "The name Unassigned is reserved." }),
  ).toBeVisible();

  const projectName = unique("Project ");
  await form.getByLabel("Project name").fill(projectName);
  await form.getByRole("button", { name: "Create project" }).click();
  await expect(page).toHaveURL(new RegExp(`${auth.origin}/app/projects/\\d+$`, "u"));
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(projectName);

  const other = await someoneElse(browser, auth);
  try {
    await join(page, other.page, auth, org, other.who.username);
    const project = await projectByApi(page, auth, org, unique("Shared "));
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

    await other.page.goto(`${auth.origin}/app/orgs/${org}/projects`);
    await expect(other.page.getByText("No projects you can see")).toBeVisible();

    await page.goto(`${auth.origin}/app/projects/${project}/settings`);
    await expect(page).toHaveURL(`${auth.origin}/app/projects/${project}`);
    const access = page.getByLabel(`Access for ${team.name}`);
    await access.selectOption("read");
    await expect
      .poll(async () =>
        (await page.request.get(`${auth.origin}/api/projects/${project}/teams`)).json(),
      )
      .toEqual([{ team: { id: team.id, name: team.name }, permission: "read" }]);

    await other.page.reload();
    await expect(projectRows(other.page)).toHaveCount(1);
    await expect(projectRows(other.page)).toContainText("Your access: Read");

    await other.page.goto(`${auth.origin}/app/projects?owner=${org}`);
    await expect(projectRows(other.page)).toHaveCount(1);
    await expect(projectRows(other.page).getByRole("link")).toHaveAttribute(
      "href",
      `/app/projects/${project}`,
    );
    await expect(projectRows(other.page)).toContainText("Read");
    await expect(other.page.getByRole("button", { name: "+ New project" })).toHaveCount(0);
    await projectRows(other.page).getByRole("link").click();
    await expect(other.page.getByRole("navigation", { name: "Project sections" })).toBeVisible();
    await expect(other.page.getByRole("region", { name: "Settings" })).toHaveCount(0);
    await expect(other.page.getByRole("region", { name: "Team access" })).toHaveCount(0);
  } finally {
    await other.close();
  }
});
