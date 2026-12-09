import { memoryHistory } from "@solidjs/router";
import { afterEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { App } from "../src/App";
import { cleanup, expectAccessible, render } from "./render";

// The app loads each page's code on the way, which takes a while on a busy machine.
const LOADS = { timeout: 5_000 };

type Role = "owner" | "member";
type Permission = "none" | "read" | "write" | "admin";

interface FakeOrg {
  id: number;
  name: string;
  base_permission: Permission;
  members: { id: number; username: string; role: Role }[];
  invited: { user_id: number; username: string; role: Role; by: string }[];
  teams: { id: number; name: string; members: number[] }[];
}

interface FakeProject {
  id: number;
  name: string;
  org: { id: number; name: string } | null;
  permission: Permission;
}

const USERS: Record<string, number> = { ada: 1, grace: 2, linus: 3 };

const FEATURES = {
  email: false,
  totp: false,
  passkeys: false,
  agents: false,
  invite_only: false,
  sso: { google: false, github: false, saml: true },
};

/**
 * services' org endpoints, kept in memory. It enforces what the UI must cope with: only owners
 * change an org, someone outside an org gets a 404, and an org keeps at least one owner.
 */
class Services {
  me = "ada";
  orgs: FakeOrg[] = [];
  projects: FakeProject[] = [];
  requests: string[] = [];
  #next = 100;

  org(name: string, members: [string, Role][]): FakeOrg {
    const made: FakeOrg = {
      id: this.#next++,
      name,
      base_permission: "read",
      members: members.map(([username, role]) => ({ id: USERS[username] ?? 0, username, role })),
      invited: [],
      teams: [],
    };
    this.orgs.push(made);
    return made;
  }

  invite(org: FakeOrg, username: string, role: Role, by: string) {
    org.invited.push({ user_id: USERS[username] ?? 0, username, role, by });
  }

  #mine = (org: FakeOrg) => org.members.find((each) => each.username === this.me);
  #view = (org: FakeOrg) => ({
    id: org.id,
    name: org.name,
    base_permission: org.base_permission,
    role: this.#mine(org)?.role ?? "member",
  });

  handle(method: string, path: string, body: Record<string, unknown>): Response {
    const ok = (value: unknown, status = 200) => Response.json(value, { status });
    const fail = (status: number, error: string) => Response.json({ error }, { status });
    const none = () => new Response(null, { status: 204 });
    this.requests.push(`${method} ${path}`);

    if (path === "/api/local") {
      return ok({ mode: "cloud" });
    }
    if (path === "/api/features") {
      return ok(FEATURES);
    }
    if (path === "/api/users/me") {
      return ok({ username: this.me, email: `${this.me}@example.com`, email_confirmed: true });
    }
    if (path === "/api/users/me/preferences") {
      return ok({ theme: "system", density: "compact", profiler_units: "percent" });
    }
    if (path === "/api/users/me/invitations") {
      return ok(
        this.orgs.flatMap((org) =>
          org.invited
            .filter((each) => each.username === this.me)
            .map((each) => ({
              org: { id: org.id, name: org.name },
              role: each.role,
              invited_by: each.by,
            })),
        ),
      );
    }
    const answer = /^\/api\/invitations\/(\d+)\/(accept|decline)$/u.exec(path);
    if (answer) {
      const org = this.orgs.find((each) => each.id === Number(answer[1]));
      const invitation = org?.invited.find((each) => each.username === this.me);
      if (!org || !invitation) {
        return fail(404, "no such invitation");
      }
      org.invited = org.invited.filter((each) => each !== invitation);
      if (answer[2] === "decline") {
        return none();
      }
      org.members.push({ id: invitation.user_id, username: this.me, role: invitation.role });
      return ok(this.#view(org));
    }
    if (path === "/api/orgs" && method === "GET") {
      return ok(this.orgs.filter((org) => this.#mine(org)).map((org) => this.#view(org)));
    }
    if (path === "/api/orgs" && method === "POST") {
      const name = String(body.name ?? "").trim();
      if (name === "" || name.length > 64) {
        return fail(400, "name must be 1 to 64 characters");
      }
      return ok(this.#view(this.org(name, [[this.me, "owner"]])), 201);
    }
    if (path === "/api/projects" && method === "GET") {
      return ok(this.projects.map((each) => ({ ...each, is_unassigned: false })));
    }
    if (path === "/api/projects" && method === "POST") {
      const org = this.orgs.find((each) => each.id === body.org_id);
      const made: FakeProject = {
        id: this.#next++,
        name: String(body.name),
        org: org ? { id: org.id, name: org.name } : null,
        permission: "admin",
      };
      this.projects.push(made);
      return ok({ ...made, is_unassigned: false }, 201);
    }

    const scoped = /^\/api\/orgs\/(\d+)(\/.*)?$/u.exec(path);
    if (!scoped) {
      return fail(404, "not mocked");
    }
    const org = this.orgs.find((each) => each.id === Number(scoped[1]));
    const mine = org && this.#mine(org);
    if (!org || !mine) {
      return fail(404, "not found");
    }
    const rest = scoped[2] ?? "";
    const owner = mine.role === "owner";
    const ownersOnly = () => fail(403, "only owners can do that");

    if (rest === "" && method === "GET") {
      return ok(this.#view(org));
    }
    if (rest === "" && method === "PATCH") {
      if (!owner) {
        return ownersOnly();
      }
      if (typeof body.name === "string") {
        const name = body.name.trim();
        if (name === "" || name.length > 64) {
          return fail(400, "name must be 1 to 64 characters");
        }
        org.name = name;
      }
      if (typeof body.base_permission === "string") {
        org.base_permission = body.base_permission as Permission;
      }
      return ok(this.#view(org));
    }
    if (rest === "" && method === "DELETE") {
      if (!owner) {
        return ownersOnly();
      }
      this.orgs = this.orgs.filter((each) => each !== org);
      return none();
    }
    if (rest === "/members") {
      return ok(org.members);
    }
    const member = /^\/members\/(\d+)$/u.exec(rest);
    if (member) {
      const target = org.members.find((each) => each.id === Number(member[1]));
      if (!target) {
        return fail(404, "not a member");
      }
      if (!owner && target !== mine) {
        return ownersOnly();
      }
      const owners = org.members.filter((each) => each.role === "owner").length;
      if (target.role === "owner" && owners === 1) {
        return fail(409, "an organization needs at least one owner");
      }
      if (method === "PATCH") {
        target.role = body.role as Role;
        return ok(target);
      }
      org.members = org.members.filter((each) => each !== target);
      return none();
    }
    if (rest === "/invitations") {
      if (!owner) {
        return ownersOnly();
      }
      if (method === "GET") {
        return ok(
          org.invited.map((each) => ({
            user_id: each.user_id,
            username: each.username,
            role: each.role,
          })),
        );
      }
      const username = String(body.username);
      if (USERS[username] === undefined) {
        return fail(404, "no such user");
      }
      this.invite(org, username, body.role as Role, this.me);
      return ok({ user_id: USERS[username], username, role: body.role }, 201);
    }
    const cancel = /^\/invitations\/(\d+)$/u.exec(rest);
    if (cancel) {
      org.invited = org.invited.filter((each) => each.user_id !== Number(cancel[1]));
      return none();
    }
    if (rest === "/teams" && method === "GET") {
      return ok(org.teams.map(({ id, name }) => ({ id, name })));
    }
    if (rest === "/teams" && method === "POST") {
      if (!owner) {
        return ownersOnly();
      }
      const made = { id: this.#next++, name: String(body.name), members: [] };
      org.teams.push(made);
      return ok({ id: made.id, name: made.name }, 201);
    }
    const team = /^\/teams\/(\d+)(\/members(?:\/(\d+))?)?$/u.exec(rest);
    const found = team && org.teams.find((each) => each.id === Number(team[1]));
    if (team && found) {
      if (team[2] === undefined) {
        if (method === "DELETE") {
          org.teams = org.teams.filter((each) => each !== found);
          return none();
        }
        found.name = String(body.name);
        return ok({ id: found.id, name: found.name });
      }
      if (team[3] === undefined) {
        return ok(
          org.members
            .filter((each) => found.members.includes(each.id))
            .map(({ id, username }) => ({ id, username })),
        );
      }
      const user = Number(team[3]);
      found.members =
        method === "PUT" ? [...found.members, user] : found.members.filter((each) => each !== user);
      return none();
    }
    if (rest === "/sso") {
      return ok(null);
    }
    return fail(404, "not mocked");
  }
}

let services = new Services();

function serve() {
  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const url = new URL(
      typeof input === "string" ? input : input instanceof URL ? input.href : input.url,
      location.origin,
    );
    const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
    return Promise.resolve(services.handle(init?.method ?? "GET", url.pathname, body));
  });
}

function open(path: string) {
  serve();
  const history = memoryHistory(path);
  render(() => <App history={history} />);
  return history;
}

const sidebar = () => page.getByRole("navigation", { name: "Organizations" });
const heading = (name: string) => page.getByRole("heading", { name, level: 1 });
const toastSays = (text: string) =>
  page.getByRole("region", { name: "Notifications" }).getByText(text);

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  localStorage.clear();
  services = new Services();
});

test("with no orgs, the page explains them and creating one opens it", async () => {
  const history = open("/app/orgs");
  await expect.element(page.getByText("You are not in any organization"), LOADS).toBeVisible();
  await expect.element(sidebar().getByText("None yet")).toBeInTheDocument();
  await expectAccessible();

  // A blank name is refused by services and said in the dialog.
  await userEvent.click(page.getByRole("button", { name: "Create an organization" }));
  const dialog = page.getByRole("dialog", { name: "New organization" });
  await userEvent.fill(dialog.getByLabelText("Organization name"), "   ");
  await userEvent.click(dialog.getByRole("button", { name: "Create organization" }));
  await expect.element(dialog.getByText("Name must be 1 to 64 characters.")).toBeVisible();

  await userEvent.fill(dialog.getByLabelText("Organization name"), "Acme");
  await userEvent.click(dialog.getByRole("button", { name: "Create organization" }));
  await expect.element(heading("Acme"), LOADS).toBeVisible();
  const id = services.orgs[0]?.id;
  expect(history.get()).toBe(`/app/orgs/${id}`);
  await expect.element(toastSays("Created Acme. Invite your team next.")).toBeVisible();
  await expect
    .element(sidebar().getByRole("link", { name: "Acme Owner" }))
    .toHaveAttribute("aria-current", "page");
  // A new org opens on its members, ready to invite people.
  await expect.element(page.getByRole("region", { name: "Invitations" })).toBeVisible();
});

test("the sidebar lists every org with your role, and opens the first", async () => {
  services.org("Acme", [["ada", "owner"]]);
  const globex = services.org("Globex", [
    ["grace", "owner"],
    ["ada", "member"],
  ]);
  services.org("Not mine", [["linus", "owner"]]);
  const history = open("/app/orgs");

  await expect.element(heading("Acme"), LOADS).toBeVisible();
  await expect.element(sidebar().getByRole("link", { name: "Acme Owner" })).toBeVisible();
  await expect.element(sidebar().getByRole("link", { name: "Globex Member" })).toBeVisible();
  await expect.element(sidebar().getByText("Not mine")).not.toBeInTheDocument();

  await userEvent.click(sidebar().getByRole("link", { name: "Globex Member" }));
  await expect.element(heading("Globex")).toBeVisible();
  expect(history.get()).toBe(`/app/orgs/${globex.id}`);

  // Pages within an org keep its sidebar entry current.
  await userEvent.click(page.getByRole("link", { name: "Settings" }));
  await expect
    .element(sidebar().getByRole("link", { name: "Globex Member" }))
    .toHaveAttribute("aria-current", "page");
  await expectAccessible();
});

test("invitations come first, and joining one opens the org", async () => {
  const acme = services.org("Acme", [["grace", "owner"]]);
  const globex = services.org("Globex", [["linus", "owner"]]);
  services.invite(acme, "ada", "member", "grace");
  services.invite(globex, "ada", "owner", "linus");
  const history = open("/app/orgs");

  await expect.element(heading("Invitations"), LOADS).toBeVisible();
  expect(history.get()).toBe("/app/orgs/invitations");
  await expect
    .element(sidebar().getByRole("link", { name: "Invitations 2 waiting" }))
    .toBeVisible();
  const list = page.getByRole("list", { name: "Invitations" });
  await expect.element(list.getByText("As member, invited by grace")).toBeVisible();
  await expect.element(list.getByText("As owner, invited by linus")).toBeVisible();
  await expectAccessible();

  await userEvent.click(page.getByRole("button", { name: "Decline Globex" }));
  await expect.element(list.getByText("Globex")).not.toBeInTheDocument();
  await expect
    .element(sidebar().getByRole("link", { name: "Invitations 1 waiting" }))
    .toBeVisible();

  await userEvent.click(page.getByRole("button", { name: "Join Acme" }));
  await expect.element(heading("Acme"), LOADS).toBeVisible();
  expect(history.get()).toBe(`/app/orgs/${acme.id}`);
  await expect.element(toastSays("You joined Acme.")).toBeVisible();
  await expect.element(sidebar().getByRole("link", { name: "Acme Member" })).toBeVisible();
  // Nothing is left waiting, so the invitations link goes.
  await expect.element(sidebar().getByText("Invitations")).not.toBeInTheDocument();
});

test("declining the last invitation goes back to the landing page", async () => {
  const acme = services.org("Acme", [["grace", "owner"]]);
  services.invite(acme, "ada", "member", "grace");
  const history = open("/app/orgs/invitations");
  await expect.element(page.getByRole("button", { name: "Decline Acme" }), LOADS).toBeVisible();
  await userEvent.click(page.getByRole("button", { name: "Decline Acme" }));
  await expect.element(page.getByText("You are not in any organization"), LOADS).toBeVisible();
  expect(history.get()).toBe("/app/orgs");
});

test("an owner invites people, changes roles, and removes members", async () => {
  const acme = services.org("Acme", [
    ["ada", "owner"],
    ["grace", "member"],
  ]);
  open(`/app/orgs/${acme.id}`);
  const members = page.getByRole("list", { name: "Members" });
  await expect.element(members.getByText("ada (you)"), LOADS).toBeVisible();
  await expect.element(page.getByText("2 members.", { exact: false })).toBeVisible();

  // Someone who does not exist is refused.
  const invitations = page.getByRole("region", { name: "Invitations" });
  await userEvent.fill(invitations.getByLabelText("Username"), "nobody");
  await userEvent.click(invitations.getByRole("button", { name: "Invite" }));
  await expect.element(invitations.getByText("No such user.")).toBeVisible();
  // That is about the form, so nothing claims the page is out of date.
  await expect
    .element(page.getByRole("region", { name: "Notifications" }).getByRole("listitem"))
    .not.toBeInTheDocument();

  await userEvent.fill(invitations.getByLabelText("Username"), "linus");
  await userEvent.selectOptions(invitations.getByLabelText("Role"), "owner");
  await userEvent.click(invitations.getByRole("button", { name: "Invite" }));
  const pending = page.getByRole("list", { name: "Pending invitations" });
  await expect.element(pending.getByText("Invited as owner")).toBeVisible();
  expect(acme.invited.map((each) => each.username)).toEqual(["linus"]);
  await userEvent.click(page.getByRole("button", { name: "Cancel invitation for linus" }));
  await expect.element(page.getByText("No invitations are waiting.")).toBeVisible();

  // While ada is the only owner, her own role is locked.
  await expect
    .element(page.getByLabelText("Role for ada"))
    .toHaveAttribute("aria-disabled", "true");
  await expect.element(members.getByText("The only owner")).toBeVisible();
  await userEvent.selectOptions(page.getByLabelText("Role for grace"), "owner");
  await expect
    .poll(() => acme.members.find((each) => each.username === "grace")?.role)
    .toBe("owner");
  await expect
    .element(page.getByLabelText("Role for ada"))
    .not.toHaveAttribute("aria-disabled", "true");

  await userEvent.click(page.getByRole("button", { name: "Remove grace" }));
  await expect.element(members.getByText("grace")).not.toBeInTheDocument();
  // You leave from Settings, never by removing yourself here.
  await expect.element(page.getByRole("button", { name: "Remove ada" })).not.toBeInTheDocument();
  await expectAccessible();
});

test("a member sees the org without owner controls", async () => {
  const acme = services.org("Acme", [
    ["grace", "owner"],
    ["ada", "member"],
  ]);
  open(`/app/orgs/${acme.id}`);
  await expect.element(heading("Acme"), LOADS).toBeVisible();
  await expect
    .element(page.getByText("Only owners can invite people or change roles.", { exact: false }))
    .toBeVisible();
  await expect.element(page.getByRole("region", { name: "Invitations" })).not.toBeInTheDocument();
  await expect.element(page.getByRole("combobox")).not.toBeInTheDocument();
  await expect.element(page.getByRole("button", { name: /^Remove /u })).not.toBeInTheDocument();
  // Single sign-on is set up by owners, so its tab is not offered.
  await expect
    .element(
      page.getByRole("navigation", { name: "Organization pages" }).getByText("Single sign-on"),
    )
    .not.toBeInTheDocument();

  await userEvent.click(page.getByRole("link", { name: "Settings" }));
  await expect.element(page.getByText("Only owners can rename the organization.")).toBeVisible();
  await expect
    .element(page.getByRole("combobox", { name: "Base permission" }))
    .toHaveAttribute("aria-disabled", "true");
  await expect
    .element(page.getByRole("button", { name: "Delete organization" }))
    .not.toBeInTheDocument();
});

test("a member leaves after confirming, and lands on their next org", async () => {
  const acme = services.org("Acme", [
    ["grace", "owner"],
    ["ada", "member"],
  ]);
  const globex = services.org("Globex", [["ada", "owner"]]);
  const history = open(`/app/orgs/${acme.id}/settings`);

  await expect
    .element(page.getByRole("button", { name: "Leave organization" }), LOADS)
    .toBeVisible();
  await userEvent.click(page.getByRole("button", { name: "Leave organization" }));
  const dialog = page.getByRole("dialog", { name: "Leave Acme?" });
  await userEvent.click(dialog.getByRole("button", { name: "Cancel" }));
  expect(acme.members).toHaveLength(2);

  await userEvent.click(page.getByRole("button", { name: "Leave organization" }));
  await userEvent.click(dialog.getByRole("button", { name: "Leave" }));
  await expect.element(heading("Globex"), LOADS).toBeVisible();
  expect(history.get()).toBe(`/app/orgs/${globex.id}`);
  await expect.element(toastSays("You left Acme.")).toBeVisible();
  await expect.element(sidebar().getByText("Acme")).not.toBeInTheDocument();
  expect(acme.members.map((each) => each.username)).toEqual(["grace"]);
});

test("the only owner is told how to leave instead of being offered it", async () => {
  const acme = services.org("Acme", [
    ["ada", "owner"],
    ["grace", "member"],
  ]);
  open(`/app/orgs/${acme.id}/settings`);
  await expect
    .element(page.getByText("You are the only owner.", { exact: false }), LOADS)
    .toBeVisible();
  await expect
    .element(page.getByRole("button", { name: "Leave organization" }))
    .not.toBeInTheDocument();
});

test("an owner renames the org and changes its base permission", async () => {
  const acme = services.org("Acme", [["ada", "owner"]]);
  open(`/app/orgs/${acme.id}/settings`);
  const general = page.getByRole("region", { name: "General" });
  const name = general.getByLabelText("Organization name");
  await expect.element(name, LOADS).toHaveValue("Acme");

  await userEvent.clear(name);
  await userEvent.fill(name, "   ");
  await userEvent.click(general.getByRole("button", { name: "Save" }));
  await expect.element(general.getByText("Name must be 1 to 64 characters.")).toBeVisible();

  await userEvent.clear(name);
  await userEvent.fill(name, "Acme Labs");
  await userEvent.click(general.getByRole("button", { name: "Save" }));
  // The header and the sidebar both follow the new name.
  await expect.element(heading("Acme Labs")).toBeVisible();
  await expect.element(sidebar().getByRole("link", { name: "Acme Labs Owner" })).toBeVisible();
  await expect.element(general.getByText("Saved")).toBeVisible();

  await userEvent.selectOptions(page.getByRole("combobox", { name: "Base permission" }), "write");
  await expect.poll(() => acme.base_permission).toBe("write");
  await expect
    .element(page.getByRole("region", { name: "Base permission" }).getByText("Saved"))
    .toBeVisible();
  await expectAccessible();
});

test("deleting an org takes its name typed out", async () => {
  const acme = services.org("Acme", [["ada", "owner"]]);
  const history = open(`/app/orgs/${acme.id}/settings`);
  await expect
    .element(page.getByRole("button", { name: "Delete organization" }), LOADS)
    .toBeVisible();
  await userEvent.click(page.getByRole("button", { name: "Delete organization" }));
  const dialog = page.getByRole("dialog", { name: "Delete Acme?" });
  const confirm = dialog.getByLabelText("Type Acme to confirm");
  const remove = dialog.getByRole("button", { name: "Delete for good" });

  await expect.element(remove).toHaveAttribute("aria-disabled", "true");
  // A near miss does nothing, even submitted from the keyboard.
  await userEvent.fill(confirm, "acme");
  await userEvent.keyboard("{Enter}");
  expect(services.orgs).toHaveLength(1);

  await userEvent.fill(confirm, "Acme");
  await expect.element(remove).not.toHaveAttribute("aria-disabled", "true");
  await userEvent.click(remove);
  await expect.element(page.getByText("You are not in any organization"), LOADS).toBeVisible();
  expect(history.get()).toBe("/app/orgs");
  expect(services.orgs).toHaveLength(0);
  await expect.element(toastSays("Deleted Acme.")).toBeVisible();
});

test("a page from before a demotion is told, and hides what they can no longer do", async () => {
  const acme = services.org("Acme", [
    ["grace", "owner"],
    ["ada", "owner"],
  ]);
  open(`/app/orgs/${acme.id}/settings`);
  const general = page.getByRole("region", { name: "General" });
  await expect.element(general.getByLabelText("Organization name"), LOADS).toBeVisible();

  // Another owner makes ada a member while her page still shows owner controls.
  const ada = acme.members.find((each) => each.username === "ada");
  if (ada) {
    ada.role = "member";
  }
  await userEvent.click(general.getByRole("button", { name: "Save" }));
  await expect
    .element(toastSays("Only owners can do that. Your role may have changed."))
    .toBeVisible();
  await expect.element(page.getByText("Only owners can rename the organization.")).toBeVisible();
  await expect.element(page.getByTitle("Your role")).toHaveTextContent("Member");
});

test("an org you are not in, or an ID that is not one, says so", async () => {
  services.org("Acme", [["ada", "owner"]]);
  open("/app/orgs/999");
  await expect.element(page.getByText("You are not in this organization"), LOADS).toBeVisible();
  // The sidebar is still there to pick another.
  await expect.element(sidebar().getByRole("link", { name: "Acme Owner" })).toBeVisible();
  cleanup();

  open("/app/orgs/abc");
  await expect.element(page.getByText("Page not found"), LOADS).toBeVisible();
});

test("teams: an owner makes one, fills it, renames it, and deletes it after confirming", async () => {
  const acme = services.org("Acme", [
    ["ada", "owner"],
    ["grace", "member"],
  ]);
  open(`/app/orgs/${acme.id}/teams`);
  await expect.element(page.getByText("No teams yet"), LOADS).toBeVisible();

  const create = page.getByRole("region", { name: "New team" });
  await userEvent.fill(create.getByLabelText("Team name"), "backend");
  await userEvent.click(create.getByRole("button", { name: "Create team" }));
  const card = page.getByRole("region", { name: "backend" });
  await expect.element(card.getByText("Nobody is on this team yet.")).toBeVisible();

  await userEvent.selectOptions(card.getByLabelText("Add to backend"), "grace");
  await userEvent.click(card.getByRole("button", { name: "Add" }));
  await expect
    .element(page.getByRole("list", { name: "Members of backend" }).getByText("grace"))
    .toBeVisible();

  await userEvent.click(page.getByRole("button", { name: "Rename backend" }));
  const rename = page.getByLabelText("Team name").last();
  await userEvent.clear(rename);
  await userEvent.fill(rename, "platform");
  await userEvent.click(page.getByRole("button", { name: "Save" }));
  await expect.element(page.getByRole("region", { name: "platform" })).toBeVisible();

  await userEvent.click(page.getByRole("button", { name: "Delete platform" }));
  const dialog = page.getByRole("dialog", { name: "Delete platform?" });
  await userEvent.click(dialog.getByRole("button", { name: "Delete team" }));
  await expect.element(page.getByText("No teams yet")).toBeVisible();
  expect(acme.teams).toHaveLength(0);
});

test("projects: lists the org's own, and a new one opens on its setup page", async () => {
  const acme = services.org("Acme", [["ada", "owner"]]);
  services.projects.push(
    { id: 1, name: "checkout", org: { id: acme.id, name: "Acme" }, permission: "admin" },
    { id: 2, name: "personal", org: null, permission: "admin" },
  );
  const history = open(`/app/orgs/${acme.id}/projects`);
  const list = page.getByRole("list", { name: "Projects" });
  await expect
    .element(list.getByRole("link", { name: "checkout" }), LOADS)
    .toHaveAttribute("href", "/app/projects/1");
  await expect.element(list.getByText("personal")).not.toBeInTheDocument();

  const create = page.getByRole("region", { name: "New project" });
  await userEvent.fill(create.getByLabelText("Project name"), "payments");
  await userEvent.click(create.getByRole("button", { name: "Create project" }));
  await expect.poll(() => history.get(), LOADS).toMatch(/^\/app\/projects\/\d+$/u);
  expect(services.projects.at(-1)).toMatchObject({ name: "payments", org: { id: acme.id } });
});

test("signed out, the orgs page sends you to sign in and back", async () => {
  vi.spyOn(window, "fetch").mockImplementation((input) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url.endsWith("/api/local")) {
      return Promise.resolve(Response.json({ mode: "cloud" }));
    }
    if (url.endsWith("/api/features")) {
      return Promise.resolve(Response.json(FEATURES));
    }
    return Promise.resolve(Response.json({ error: "sign in" }, { status: 401 }));
  });
  const history = memoryHistory("/app/orgs/7/teams");
  render(() => <App history={history} />);
  await expect.poll(() => history.get(), LOADS).toBe("/app/login?next=%2Fapp%2Forgs%2F7%2Fteams");
});
