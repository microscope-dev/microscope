import { afterEach, describe, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import {
  folded as isSidebarFolded,
  isFoldKey,
  restoreFolded,
  setFolded,
  setFoldedTransient,
} from "../src/shell/fold";
import { type MockCloudOptions, mountApp, navigateTo } from "./cloud-api";
import { act, expectAccessible } from "./render";

const ORG = { id: 4, name: "Acme", role: "owner", base_permission: "read" };
const PROJECT = { id: 2, name: "payments", org: ORG, permission: "admin" };
const LOADS = { timeout: 5_000 };

const ANSWERS = {
  "/api/users/me/preferences": { mode: "light", density: "compact" },
  "/api/users/me/visits": { visits: [] },
  "/api/orgs": [ORG],
  "/api/projects": [PROJECT],
  "/api/users/me/invitations": [],
};

const mount = (path: string, options: MockCloudOptions = {}) =>
  mountApp(path, { answers: ANSWERS, ...options }).history;

const nav = () => page.getByRole("navigation", { name: "Main" });
const link = (name: string) => nav().getByRole("link", { name, exact: true });
const railed = () => document.querySelector("[data-rail]") !== null;
const heading = (name: string) => page.getByRole("heading", { level: 1, name, exact: true });

afterEach(async () => {
  vi.restoreAllMocks();
  await page.viewport(1440, 900);
});

describe("on a desktop", () => {
  test("links keep the organization and a clicked link keeps focus", async () => {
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
      await navigateTo(history, path);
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

test("until services answers, app pages keep the sidebar and sign-in pages do not", async () => {
  await page.viewport(1440, 900);
  const history = mount("/app", { me: new Promise<null>(() => {}) });
  await expect.element(nav(), LOADS).toBeVisible();
  await expect.element(page.getByRole("button", { name: /^Account:/u })).not.toBeInTheDocument();
  await navigateTo(history, "/app/login");
  await expect.element(nav()).not.toBeInTheDocument();
});

test("Ctrl+K collapses sidebar on standard pages and signed-out [ is a no-op", async () => {
  await page.viewport(1440, 900);
  mount("/app");
  await expect.element(heading("Recent"), LOADS).toBeVisible();
  await userEvent.keyboard("{Control>}k{/Control}");
  const palette = page.getByRole("combobox", { name: "Search commands" });
  await expect.element(palette).toHaveFocus();
  await userEvent.fill(palette, "collapse sidebar");
  await userEvent.click(page.getByRole("option", { name: /Collapse sidebar/u }));
  await expect.poll(railed).toBe(true);

  localStorage.clear();
  mount("/app/login", { me: null });
  await expect
    .element(page.getByRole("link", { name: "Sign in", exact: true }), LOADS)
    .toBeVisible();
  await userEvent.keyboard("[[");
  expect(localStorage.getItem("microscope-sidebar")).toBeNull();
});

test("transient sidebar fold collapses without touching storage and restores saved state", () => {
  localStorage.clear();
  act(() => setFolded(false));
  expect(isSidebarFolded()).toBe(false);

  act(() => setFoldedTransient(true));
  expect(isSidebarFolded()).toBe(true);
  expect(localStorage.getItem("microscope-sidebar")).toBe("open");

  act(() => restoreFolded());
  expect(isSidebarFolded()).toBe(false);

  // Explicit user toggle during transient fold updates saved state.
  act(() => setFoldedTransient(true));
  act(() => setFolded(false));
  act(() => restoreFolded());
  expect(isSidebarFolded()).toBe(false);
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
