import type { Browser, Page } from "@playwright/test";

import { type AuthApp, expect, type Person, signedIn } from "./accounts";

/** A second person in their own browser context, signed in. */
export async function someoneElse(
  browser: Browser,
  app: AuthApp,
): Promise<{ page: Page; who: Person; close(): Promise<void> }> {
  const context = await browser.newContext();
  const page = await context.newPage();
  const who = await signedIn(page, app);
  return { page, who, close: () => context.close() };
}

/** Makes an org through the UI and returns its ID from the URL. */
export async function makeOrg(page: Page, app: AuthApp, name: string): Promise<number> {
  await page.goto(`${app.origin}/app/orgs`);
  await page.getByRole("button", { name: "+ New organization" }).click();
  const dialog = page.getByRole("dialog", { name: "New organization" });
  await dialog.getByLabel("Organization name").fill(name);
  await dialog.getByRole("button", { name: "Create organization" }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(name);
  const id = Number(/\/app\/orgs\/(\d+)$/u.exec(page.url())?.[1]);
  expect(id).toBeGreaterThan(0);
  return id;
}

/** An org's entry in the Organizations sidebar, which shows your role in it. */
export const orgLink = (page: Page, name: string) =>
  page.getByRole("navigation", { name: "Organizations" }).getByRole("link", { name });

export async function inviteByUi(page: Page, username: string, role: "Member" | "Owner") {
  const form = page.getByRole("region", { name: "Invitations" });
  await form.getByLabel("Username").fill(username);
  await form.getByLabel("Role").selectOption({ label: role });
  await form.getByRole("button", { name: "Invite" }).click();
  await expect(
    page.getByRole("list", { name: "Pending invitations" }).getByText(username),
  ).toBeVisible();
}

/** Brings someone into an org through the API, for tests about what comes after. */
export async function join(
  owner: Page,
  member: Page,
  app: AuthApp,
  org: number,
  username: string,
): Promise<void> {
  const invited = await owner.request.post(`${app.origin}/api/orgs/${org}/invitations`, {
    data: { username, role: "member" },
  });
  expect(invited.status(), await invited.text()).toBe(201);
  const accepted = await member.request.post(`${app.origin}/api/invitations/${org}/accept`);
  expect(accepted.status(), await accepted.text()).toBe(200);
}

/** Makes an org through the API and returns its ID. */
export async function orgByApi(page: Page, app: AuthApp, name: string): Promise<number> {
  const made = await page.request.post(`${app.origin}/api/orgs`, { data: { name } });
  expect(made.status(), await made.text()).toBe(201);
  return ((await made.json()) as { id: number }).id;
}

/** Makes a project in an org through the API and returns its ID. */
export async function projectByApi(
  page: Page,
  app: AuthApp,
  org: number,
  name: string,
): Promise<number> {
  const made = await page.request.post(`${app.origin}/api/projects`, {
    data: { name, org_id: org },
  });
  expect(made.status(), await made.text()).toBe(201);
  return ((await made.json()) as { id: number }).id;
}

/** How many lines a table row header's name wraps onto. */
export function linesOf(page: Page, rowHeader: string): Promise<number> {
  return page.getByRole("rowheader", { name: rowHeader, exact: true }).evaluate((cell) => {
    const range = document.createRange();
    range.selectNodeContents(cell.firstChild ?? cell);
    return new Set([...range.getClientRects()].map((rect) => Math.round(rect.top))).size;
  });
}

/** Changes someone's role in an org through the API, as another owner would. */
export async function roleByApi(
  owner: Page,
  app: AuthApp,
  org: number,
  username: string,
  role: "member" | "owner",
): Promise<void> {
  const members = (await (
    await owner.request.get(`${app.origin}/api/orgs/${org}/members`)
  ).json()) as { id: number; username: string }[];
  const id = members.find((each) => each.username === username)?.id;
  expect(id).toBeDefined();
  const changed = await owner.request.patch(`${app.origin}/api/orgs/${org}/members/${id}`, {
    data: { role },
  });
  expect(changed.status(), await changed.text()).toBe(200);
}
