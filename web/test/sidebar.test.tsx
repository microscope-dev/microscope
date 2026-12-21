import { memoryHistory, type MemoryHistoryAdapter } from "@solidjs/router";
import { flush } from "solid-js";
import { afterEach, describe, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { App } from "../src/App";
import { isFoldKey, setFolded } from "../src/shell/fold";
import { act, expectAccessible, render } from "./render";

const FEATURES = {
  email: true,
  totp: true,
  passkeys: true,
  agents: true,
  sso: { google: false, github: false, saml: false },
};
const ORG = { id: 4, name: "Acme", role: "owner", base_permission: "read" };
const PROJECT = { id: 2, name: "payments", org: ORG, permission: "admin" };

// The app loads each page's code on the way, which takes a while on a busy machine.
const LOADS = { timeout: 5_000 };

interface Server {
  mode?: "cloud" | "local";
  /** Who /api/users/me says is signed in. A promise holds the answer back. */
  me?: Record<string, unknown> | null | Promise<null>;
}

function mount(path: string, server: Server = {}): MemoryHistoryAdapter {
  const { mode = "cloud", me = { username: "ada", email: "ada@example.com" } } = server;
  vi.spyOn(window, "fetch").mockImplementation(async (input) => {
    const raw = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const { pathname } = new URL(raw, window.location.href);
    if (pathname === "/api/local") {
      return Response.json({ mode, version: "0.1.0" });
    }
    if (pathname === "/api/features") {
      return Response.json(FEATURES);
    }
    const account = await me;
    if (!account) {
      return Response.json({ error: "sign in" }, { status: 401 });
    }
    const answers: Record<string, unknown> = {
      "/api/users/me": account,
      "/api/users/me/preferences": { mode: "light", density: "compact" },
      "/api/users/me/visits": { visits: [] },
      "/api/orgs": [ORG],
      "/api/projects": [PROJECT],
      "/api/users/me/invitations": [],
    };
    return pathname in answers
      ? Response.json(answers[pathname])
      : Response.json({ error: "not here" }, { status: 404 });
  });
  const history = memoryHistory(path);
  render(() => <App history={history} />);
  return history;
}

const nav = () => page.getByRole("navigation", { name: "Main" });
const link = (name: string) => nav().getByRole("link", { name, exact: true });
const labels = () =>
  nav()
    .getByRole("link")
    .elements()
    .map((each) => each.textContent);
const width = () => document.querySelector("[data-sidebar]")?.getBoundingClientRect().width ?? 0;
const railed = () => document.querySelector("[data-rail]") !== null;
const heading = (name: string) => page.getByRole("heading", { level: 1, name, exact: true });

const go = async (history: MemoryHistoryAdapter, path: string) => {
  history.set({ value: path });
  await expect.poll(() => history.get()).toBe(path);
  flush();
};

afterEach(async () => {
  vi.restoreAllMocks();
  await page.viewport(1440, 900);
});

describe("on a desktop", () => {
  test("lists every section and marks where you are", async () => {
    await page.viewport(1440, 900);
    const history = mount("/app");
    await expect.element(heading("Recent"), LOADS).toBeVisible();
    expect(labels()).toEqual([
      "Recent",
      "Dashboards",
      "Visualizers",
      "Investigations",
      "Captures",
      "Machines",
      "Projects",
      "Live fleet",
    ]);
    const marked = () =>
      [...nav().element().querySelectorAll("[aria-current]")].map((each) => [
        each.textContent,
        each.getAttribute("aria-current"),
      ]);
    expect(marked()).toEqual([["Recent", "page"]]);
    await expectAccessible();

    await go(history, "/app/projects");
    await expect.poll(marked).toEqual([["Projects", "page"]]);
    await go(history, "/app/projects/2");
    await expect.poll(marked).toEqual([["Projects", "true"]]);
    await go(history, "/app/orgs");
    await expect.poll(marked).toEqual([]);
  });

  test("links keep the organization, and a clicked link keeps focus", async () => {
    await page.viewport(1440, 900);
    const history = mount("/app/projects?owner=4");
    await expect.element(heading("Projects"), LOADS).toBeVisible();
    await expect.element(link("Live fleet")).toHaveAttribute("href", "/app/dashboards/live?org=4");
    const target = link("Dashboards").element() as HTMLElement;
    await userEvent.click(target);
    await expect.element(heading("Dashboards")).toBeVisible();
    expect(history.get()).toBe("/app/dashboards?owner=4");
    expect(document.activeElement).toBe(target);
  });

  test("folds to icons that still have names, and remembers it", async () => {
    await page.viewport(1440, 900);
    mount("/app");
    await expect.element(heading("Recent"), LOADS).toBeVisible();
    const main = document.querySelector("main") as HTMLElement;
    const open = main.clientWidth;
    expect(width()).toBe(216);
    await expect.element(link("Machines")).not.toHaveAttribute("title");

    const fold = page.getByRole("button", { name: "Collapse sidebar" });
    await expect.element(fold).toHaveAttribute("aria-expanded", "true");
    await userEvent.click(fold);
    const unfold = page.getByRole("button", { name: "Expand sidebar" });
    await expect.element(unfold).toHaveAttribute("aria-expanded", "false");
    await expect.element(unfold).toHaveFocus();
    expect(width()).toBeLessThan(60);
    expect(main.clientWidth - open).toBe(216 - width());
    await expect.element(link("Machines")).toHaveAttribute("title", "Machines");
    await expect.element(page.getByRole("button", { name: "Search" })).toBeVisible();
    await expect.element(page.getByRole("button", { name: "Account: ada" })).toBeVisible();
    await expectAccessible();

    // A fresh load of the module reads what this one stored.
    vi.resetModules();
    const later = await import("../src/shell/fold");
    expect(later.folded()).toBe(true);
    await userEvent.click(unfold);
    expect(width()).toBe(216);
    vi.resetModules();
    expect((await import("../src/shell/fold")).folded()).toBe(false);
  });

  test("[ folds it, except while typing or in a dialog, and Ctrl+K lists it", async () => {
    await page.viewport(1440, 900);
    mount("/app");
    await expect.element(heading("Recent"), LOADS).toBeVisible();
    await userEvent.keyboard("[[");
    expect(railed()).toBe(true);
    await userEvent.keyboard("[[");
    expect(railed()).toBe(false);

    const search = page.getByRole("searchbox", { name: "Search" });
    await expect.element(search, LOADS).toBeVisible();
    await userEvent.click(search);
    await userEvent.keyboard("a[[b");
    await expect.element(search).toHaveValue("a[b");
    expect(railed()).toBe(false);

    await userEvent.keyboard("{Control>}k{/Control}");
    const palette = page.getByRole("combobox", { name: "Search commands" });
    await expect.element(palette).toHaveFocus();
    await userEvent.fill(palette, "collapse sidebar");
    await userEvent.click(page.getByRole("option", { name: /Collapse sidebar/u }));
    await expect.poll(railed).toBe(true);
  });

  test("the account menu opens above its button, inside the window", async () => {
    await page.viewport(1440, 600);
    mount("/app", { me: { username: "ada", email: "a@example.com", super_admin: true } });
    const account = page.getByRole("button", { name: "Account: ada" });
    await expect.element(account, LOADS).toBeVisible();
    for (const folded of [false, true]) {
      act(() => setFolded(folded));
      await userEvent.click(account);
      const menu = page.getByRole("menu").element().getBoundingClientRect();
      const button = account.element().getBoundingClientRect();
      expect(menu.bottom).toBeLessThanOrEqual(button.top);
      expect(menu.top).toBeGreaterThanOrEqual(0);
      expect(menu.left).toBeGreaterThanOrEqual(0);
      expect(
        page
          .getByRole("menuitem")
          .elements()
          .map((each) => each.textContent),
      ).toEqual(["Account", "Organizations", "Admin", "Sign out"]);
      await expectAccessible();
      await userEvent.keyboard("{Escape}");
      await expect.element(account).toHaveFocus();
    }
  });

  test("a short window scrolls the nav and keeps the account in reach", async () => {
    await page.viewport(1440, 260);
    mount("/app");
    const account = page.getByRole("button", { name: "Account: ada" });
    await expect.element(account, LOADS).toBeVisible();
    expect(account.element().getBoundingClientRect().bottom).toBeLessThanOrEqual(260);
    const list = nav().element();
    expect(list.scrollHeight).toBeGreaterThan(list.clientHeight);
  });

  test("every page starts at the same edge, and only settings are capped", async () => {
    await page.viewport(1920, 900);
    const history = mount("/app");
    await expect.element(heading("Recent"), LOADS).toBeVisible();
    const place = () => {
      const [head, body] = document.querySelector("main h1")?.closest("main > div")?.children ?? [];
      const last = head?.parentElement?.lastElementChild ?? body;
      const box = last?.getBoundingClientRect();
      return { left: box?.left, width: box?.width ?? 0 };
    };
    const { left, width: full } = place();
    expect(full).toBeGreaterThan(1600);
    for (const [path, title, wide] of [
      ["/app/dashboards", "Dashboards", true],
      ["/app/visualizers", "Visualizers", true],
      ["/app/projects/2", "payments", true],
      ["/app/projects/2/symbols", "payments", false],
      ["/app/account", "Account", false],
      ["/app/orgs", "Organizations", false],
      ["/app/orgs/4", "Acme", false],
      ["/app/admin", "Super Admin", false],
    ] as const) {
      await go(history, path);
      await expect.element(heading(title), LOADS).toBeVisible();
      await expect.poll(place, { message: path }).toEqual({ left, width: wide ? full : 900 });
    }
  });
});

test("on a tablet it is a rail whose button opens the sheet", async () => {
  await page.viewport(800, 900);
  mount("/app");
  await expect.element(heading("Recent"), LOADS).toBeVisible();
  expect(railed()).toBe(true);
  await userEvent.click(page.getByRole("button", { name: "Open navigation" }));
  const sheet = page.getByRole("dialog", { name: "Navigation" });
  await expect.element(sheet.getByRole("link", { name: "Machines" })).toBeVisible();
  await expectAccessible();

  // Growing the window brings the sidebar back, so the sheet goes, and stays gone.
  await page.viewport(1440, 900);
  await expect.element(sheet).not.toBeInTheDocument();
  expect(railed()).toBe(false);
  await page.viewport(800, 900);
  await expect.poll(railed).toBe(true);
  await expect.element(sheet).not.toBeInTheDocument();
});

test("on a phone a strip opens the sheet, and following a link closes it", async () => {
  await page.viewport(390, 844);
  const history = mount("/app");
  await expect.element(heading("Recent"), LOADS).toBeVisible();
  await expect.element(nav()).not.toBeInTheDocument();
  const opener = page.getByRole("button", { name: "Open navigation" });
  await userEvent.click(opener);
  const sheet = page.getByRole("dialog", { name: "Navigation" });
  await expectAccessible();
  for (const each of sheet.getByRole("link").elements()) {
    expect(each.getBoundingClientRect().height, each.textContent ?? "").toBeGreaterThanOrEqual(44);
  }
  await userEvent.click(sheet.getByRole("link", { name: "Projects" }));
  await expect.element(sheet).not.toBeInTheDocument();
  expect(history.get()).toBe("/app/projects");

  await userEvent.click(opener);
  await userEvent.click(sheet.getByRole("button", { name: "Account: ada" }));
  await userEvent.click(page.getByRole("menuitem", { name: "Sign out" }));
  await expect.element(sheet).not.toBeInTheDocument();
  await expect.element(page.getByRole("dialog", { name: "Sign out?" })).toBeVisible();
});

test("signed out, a strip offers sign in and there is nothing to fold", async () => {
  await page.viewport(1440, 900);
  mount("/app/login", { me: null });
  await expect
    .element(page.getByRole("link", { name: "Sign in", exact: true }), LOADS)
    .toBeVisible();
  await expect.element(nav()).not.toBeInTheDocument();
  await expect
    .element(page.getByRole("button", { name: "Open navigation" }))
    .not.toBeInTheDocument();
  await userEvent.keyboard("[[");
  act(() => {});
  expect(localStorage.getItem("microscope-sidebar")).toBeNull();
  await expectAccessible();
});

test("until services answers, app pages keep the sidebar and sign-in pages do not", async () => {
  await page.viewport(1440, 900);
  const history = mount("/app", { me: new Promise<null>(() => {}) });
  await expect.element(nav(), LOADS).toBeVisible();
  await expect.element(page.getByRole("button", { name: /^Account:/u })).not.toBeInTheDocument();
  await go(history, "/app/login");
  await expect.element(nav()).not.toBeInTheDocument();
});

test("microscope web lists its own products and settings", async () => {
  await page.viewport(1440, 900);
  mount("/app/dashboards", { mode: "local", me: null });
  await expect.element(heading("Dashboards"), LOADS).toBeVisible();
  expect(labels()).toEqual(["Debugger", "Dashboards", "Visualizers"]);
  await userEvent.click(page.getByRole("button", { name: "Settings" }));
  await userEvent.click(page.getByRole("menuitem", { name: "Theme and fonts…" }));
  await expect.element(page.getByRole("dialog", { name: "Theme and fonts" })).toBeVisible();
});

test.each([
  ["a plain [", { key: "[" }, true],
  ["AltGr on Windows", { key: "[", ctrlKey: true, altKey: true }, true],
  ["Option on a Mac", { key: "[", altKey: true }, true],
  ["Ctrl+[", { key: "[", ctrlKey: true }, false],
  ["Cmd+[, which goes back", { key: "[", metaKey: true }, false],
  ["another key", { key: "]" }, false],
])("isFoldKey on %s", (_, init, folds) => {
  expect(isFoldKey(new KeyboardEvent("keydown", init))).toBe(folds);
});

test.each(["input", "textarea", "select"])("[ typed in a %s is text", (tag) => {
  const field = document.createElement(tag);
  document.body.append(field);
  let asked: boolean | undefined;
  field.addEventListener("keydown", (event) => {
    asked = isFoldKey(event);
  });
  field.dispatchEvent(new KeyboardEvent("keydown", { key: "[", bubbles: true }));
  field.remove();
  expect(asked).toBe(false);
});
