import { memoryHistory } from "@solidjs/router";
import { afterEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { App } from "../src/App";
import { expectAccessible, render } from "./render";

const LOADS = { timeout: 5_000 };
const org = (id: number, name: string, role: string) => ({
  id,
  name,
  role,
  base_permission: "read",
});

/** Services with one org and one invitation, which a decline removes. */
function mount(orgs: unknown[], invitations: unknown[]) {
  const waiting = [...invitations];
  const sent: string[] = [];
  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const raw = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const { pathname } = new URL(raw, window.location.href);
    if (init?.method === "POST") {
      sent.push(pathname);
      waiting.pop();
      return Promise.resolve(new Response(null, { status: 204 }));
    }
    const answers: Record<string, unknown> = {
      "/api/local": { mode: "cloud" },
      "/api/features": {
        email: true,
        totp: true,
        passkeys: true,
        agents: true,
        sso: { google: false, github: false, saml: false },
      },
      "/api/users/me": { username: "ada", email: "ada@example.com" },
      "/api/users/me/invitations": waiting,
      "/api/orgs": orgs,
    };
    return Promise.resolve(
      pathname in answers
        ? Response.json(answers[pathname])
        : Response.json({ error: "not here" }, { status: 404 }),
    );
  });
  const history = memoryHistory("/app/orgs");
  render(() => <App history={history} />);
  return sent;
}

afterEach(() => {
  vi.restoreAllMocks();
});

test("lists invitations above your organizations, and declining one removes it", async () => {
  await page.viewport(1440, 900);
  const sent = mount(
    [org(4, "Acme", "owner"), org(5, "Birch", "member")],
    [{ org: { id: 9, name: "Cedar" }, role: "member", invited_by: "grace", created_at: 0 }],
  );
  const yours = page.getByRole("list", { name: "Organizations" });
  await expect.element(yours, LOADS).toBeVisible();
  expect(
    yours
      .getByRole("listitem")
      .elements()
      .map((each) => each.textContent),
  ).toEqual(["AcmeOwner", "BirchMember"]);
  await expect
    .element(yours.getByRole("link", { name: "Acme" }))
    .toHaveAttribute("href", "/app/orgs/4");

  const asking = page.getByRole("list", { name: "Invitations" });
  await expect.element(asking.getByText("As member, invited by grace")).toBeVisible();
  expect(
    asking.element().compareDocumentPosition(yours.element()) & Node.DOCUMENT_POSITION_FOLLOWING,
  ).toBeTruthy();
  await expectAccessible();

  await userEvent.click(page.getByRole("button", { name: "Decline Cedar" }));
  await expect.element(asking).not.toBeInTheDocument();
  expect(sent).toEqual(["/api/invitations/9/decline"]);
  await expect.element(yours).toBeVisible();
});

test("explains organizations to someone in none, and offers to make one", async () => {
  await page.viewport(1440, 900);
  mount([], []);
  await expect.element(page.getByText("You are not in any organization"), LOADS).toBeVisible();
  await expect.element(page.getByRole("region", { name: "Invitations" })).not.toBeInTheDocument();
  await userEvent.click(page.getByRole("button", { name: "+ New organization" }));
  await expect.element(page.getByRole("dialog", { name: "New organization" })).toBeVisible();
});
