import { memoryHistory } from "@solidjs/router";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { App } from "../src/App";
import { render } from "./render";

const LOADS = { timeout: 5_000 };

beforeEach(() => page.viewport(1440, 900));

afterEach(() => {
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

interface WireInviteCode {
  id: number;
  code: string;
  note: string;
  created_by: string | null;
  created_at: number;
  used_by: string | null;
  used_by_email: string | null;
  used_at: number | null;
  revoked_at: number | null;
}

test("super admin can create, view, and revoke invite codes", async () => {
  const codes: WireInviteCode[] = [
    {
      id: 1,
      code: "ABCD-EFGH-JKLM",
      note: "Alice",
      created_by: "admin",
      created_at: 1_765_000_000,
      used_by: "alice",
      used_by_email: "alice@example.com",
      used_at: 1_765_003_600,
      revoked_at: null,
    },
  ];
  let nextId = 2;

  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    if (url.endsWith("/api/local")) {
      return Promise.resolve(Response.json({ mode: "cloud" }));
    }
    if (url.endsWith("/api/features")) {
      return Promise.resolve(
        Response.json({
          email: false,
          totp: false,
          passkeys: false,
          agents: false,
          invite_only: true,
          sso: { google: true, github: false, saml: false },
        }),
      );
    }
    if (url.endsWith("/api/users/me")) {
      return Promise.resolve(
        Response.json({
          username: "admin",
          email: "admin@example.com",
          super_admin: true,
        }),
      );
    }
    if (url.endsWith("/api/admin/invite-codes") && method === "GET") {
      return Promise.resolve(Response.json(codes));
    }
    if (url.endsWith("/api/admin/invite-codes") && method === "POST") {
      const body = JSON.parse(String(init?.body ?? "{}")) as { note?: string };
      const created = {
        id: nextId,
        code: "WXYZ-2345-6789",
        note: body.note ?? "",
        created_by: "admin",
        created_at: 1_765_010_000,
        used_by: null,
        used_by_email: null,
        used_at: null,
        revoked_at: null,
      };
      nextId += 1;
      codes.unshift(created);
      return Promise.resolve(Response.json(created, { status: 201 }));
    }
    if (url.includes("/api/admin/invite-codes/") && method === "DELETE") {
      const id = Number(url.split("/").pop());
      const target = codes.find((each) => each.id === id);
      if (target) {
        target.revoked_at = 1_765_020_000;
      }
      return Promise.resolve(new Response(null, { status: 204 }));
    }
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  });

  const history = memoryHistory("/app/admin");
  render(() => <App history={history} />);

  await expect.element(page.getByRole("heading", { name: "Super Admin" }), LOADS).toBeVisible();
  await expect.element(page.getByText("ABCD-EFGH-JKLM"), LOADS).toBeVisible();
  await expect.element(page.getByText(/used by alice \(alice@example\.com\)/u)).toBeVisible();

  await userEvent.fill(page.getByLabelText("Note (optional)"), "For Bob");
  await userEvent.click(page.getByRole("button", { name: "Create invite code" }));

  await expect.element(page.getByText("New invite code (For Bob):"), LOADS).toBeVisible();
  await expect.element(page.getByRole("button", { name: "Copy code" })).toBeVisible();
  await expect.element(page.getByRole("button", { name: "Copy signup link" })).toBeVisible();

  await userEvent.click(page.getByRole("button", { name: "Revoke WXYZ-2345-6789" }));
  await expect.element(page.getByText("Revoked", { exact: true }), LOADS).toBeVisible();

  await userEvent.click(page.getByRole("button", { name: /^Account:/u }));
  await expect.element(page.getByRole("menuitem", { name: "Admin" })).toBeVisible();
});

test("non-super-admin is denied access to /app/admin and does not see Admin menu item", async () => {
  const adminRequests: string[] = [];
  vi.spyOn(window, "fetch").mockImplementation((input) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url.includes("/api/admin/")) {
      adminRequests.push(url);
    }
    if (url.endsWith("/api/local")) {
      return Promise.resolve(Response.json({ mode: "cloud" }));
    }
    if (url.endsWith("/api/features")) {
      return Promise.resolve(
        Response.json({
          email: false,
          totp: false,
          passkeys: false,
          agents: false,
          invite_only: true,
          sso: { google: false, github: false, saml: false },
        }),
      );
    }
    if (url.endsWith("/api/users/me")) {
      return Promise.resolve(
        Response.json({ username: "bob", email: "bob@example.com", super_admin: false }),
      );
    }
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  });

  const history = memoryHistory("/app/admin");
  render(() => <App history={history} />);

  await expect
    .element(page.getByText("Super admin access is required to view this page."), LOADS)
    .toBeVisible();
  expect(adminRequests).toEqual([]);

  await userEvent.click(page.getByRole("button", { name: /^Account:/u }));
  await expect.element(page.getByRole("menuitem", { name: "Account" })).toBeVisible();
  await expect.element(page.getByRole("menuitem", { name: "Admin" })).not.toBeInTheDocument();
});

test("invite-only signup pre-fills code from hash and submits it with POST /api/users", async () => {
  let submitted: unknown = null;
  let signedIn = false;

  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url.endsWith("/api/local")) {
      return Promise.resolve(Response.json({ mode: "cloud" }));
    }
    if (url.endsWith("/api/features")) {
      return Promise.resolve(
        Response.json({
          email: false,
          totp: false,
          passkeys: false,
          agents: false,
          invite_only: true,
          sso: { google: true, github: true, saml: false },
        }),
      );
    }
    if (url.endsWith("/api/users/me")) {
      return Promise.resolve(
        signedIn
          ? Response.json({ username: "carol", email: "carol@example.com", super_admin: false })
          : Response.json({ error: "not logged in" }, { status: 401 }),
      );
    }
    if (url.endsWith("/api/users") && init?.method === "POST") {
      submitted = JSON.parse(String(init.body ?? "{}"));
      signedIn = true;
      return Promise.resolve(
        Response.json(
          { id: 7, username: "carol", email: "carol@example.com", super_admin: false },
          { status: 201 },
        ),
      );
    }
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  });

  window.history.replaceState(null, "", "/app/signup#code=WXYZ-2345-6789");
  const history = memoryHistory("/app/signup");
  render(() => <App history={history} />);

  const inviteInput = page.getByLabelText("Invite code (required)");
  await expect.element(inviteInput, LOADS).toHaveValue("WXYZ-2345-6789");
  await expect.element(page.getByLabelText("Username")).toHaveFocus();
  expect(window.location.hash).toBe("");
  await expect.element(page.getByRole("button", { name: "Sign up with Google" })).toBeVisible();
  await expect.element(page.getByRole("button", { name: "Sign up with GitHub" })).toBeVisible();

  await userEvent.fill(page.getByLabelText("Username"), "carol");
  await userEvent.fill(page.getByLabelText("Email"), "carol@example.com");
  await userEvent.fill(page.getByLabelText("Password"), "correct horse battery");
  await userEvent.click(page.getByRole("button", { name: "Create account" }));

  await expect
    .poll(() => submitted, LOADS)
    .toEqual({
      username: "carol",
      email: "carol@example.com",
      password: "correct horse battery",
      invite_code: "WXYZ-2345-6789",
    });
});

test("invite-only SSO signup posts the invite code and surfaces invalid code errors inline", async () => {
  let ssoBody: unknown = null;
  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url.endsWith("/api/local")) {
      return Promise.resolve(Response.json({ mode: "cloud" }));
    }
    if (url.endsWith("/api/features")) {
      return Promise.resolve(
        Response.json({
          email: false,
          totp: false,
          passkeys: false,
          agents: false,
          invite_only: true,
          sso: { google: true, github: false, saml: false },
        }),
      );
    }
    if (url.endsWith("/api/users/me")) {
      return Promise.resolve(Response.json({ error: "not logged in" }, { status: 401 }));
    }
    if (url.endsWith("/api/sso/google/start") && init?.method === "POST") {
      ssoBody = JSON.parse(String(init.body ?? "{}"));
      return Promise.resolve(
        Response.json(
          { error: "invite code is invalid or has already been used" },
          { status: 400 },
        ),
      );
    }
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  });

  const history = memoryHistory("/app/signup");
  render(() => <App history={history} />);

  await userEvent.fill(page.getByLabelText("Invite code (required)"), "AAAA-AAAA-AAAA");
  await userEvent.click(page.getByRole("button", { name: "Sign up with Google" }));

  await expect.poll(() => ssoBody, LOADS).toEqual({ invite_code: "AAAA-AAAA-AAAA" });
  await expect
    .element(page.getByText("Invite code is invalid or has already been used."), LOADS)
    .toBeVisible();
});

test("super admin can bulk create invite codes", async () => {
  const codes: WireInviteCode[] = [];
  let bulkRequest: unknown = null;

  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    if (url.endsWith("/api/local")) {
      return Promise.resolve(Response.json({ mode: "cloud" }));
    }
    if (url.endsWith("/api/features")) {
      return Promise.resolve(
        Response.json({
          email: false,
          totp: false,
          passkeys: false,
          agents: false,
          invite_only: true,
          sso: { google: false, github: false, saml: false },
        }),
      );
    }
    if (url.endsWith("/api/users/me")) {
      return Promise.resolve(
        Response.json({ username: "admin", email: "admin@example.com", super_admin: true }),
      );
    }
    if (url.endsWith("/api/admin/invite-codes") && method === "GET") {
      return Promise.resolve(Response.json(codes));
    }
    if (url.endsWith("/api/admin/invite-codes/bulk") && method === "POST") {
      const body = JSON.parse(String(init?.body ?? "{}")) as { count: number; note?: string };
      bulkRequest = body;
      const batch: WireInviteCode[] = ["AAAA-2222-BBBB", "CCCC-3333-DDDD", "EEEE-4444-FFFF"].map(
        (code, index) => ({
          id: index + 1,
          code,
          note: body.note ?? "",
          created_by: "admin",
          created_at: 1_765_010_000 + index,
          used_by: null,
          used_by_email: null,
          used_at: null,
          revoked_at: null,
        }),
      );
      codes.unshift(...batch);
      return Promise.resolve(Response.json(batch, { status: 201 }));
    }
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  });

  const history = memoryHistory("/app/admin");
  render(() => <App history={history} />);

  await expect.element(page.getByRole("heading", { name: "Super Admin" }), LOADS).toBeVisible();
  await userEvent.fill(page.getByLabelText("Count"), "3");
  await userEvent.fill(page.getByLabelText("Note (optional)"), "Friends");
  await userEvent.click(page.getByRole("button", { name: "Create 3 invite codes" }));

  await expect.poll(() => bulkRequest, LOADS).toEqual({ count: 3, note: "Friends" });
  await expect.element(page.getByText("Created 3 invite codes (Friends):"), LOADS).toBeVisible();
  await expect.element(page.getByRole("button", { name: "Copy all codes" })).toBeVisible();
  await expect.element(page.getByRole("button", { name: "Copy all signup links" })).toBeVisible();
  await expect.element(page.getByLabelText("Count")).toHaveValue(1);
});
