import { createRouter, memoryHistory } from "@solidjs/router";
import { afterEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { UnknownProjects } from "../src/projects/UnknownProjects";
import { expectAccessible, render } from "./render";

afterEach(() => {
  vi.restoreAllMocks();
});

test("lists unknown MICROSCOPE_PROJECT names and creates the missing project on click", async () => {
  const created: unknown[] = [];
  vi.spyOn(window, "fetch").mockImplementation((input, init) => {
    const raw = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const url = new URL(raw, window.location.href);
    if (url.pathname === "/api/projects/unknown") {
      return Promise.resolve(Response.json([{ name: "typo-shop", machines: 2 }]));
    }
    if (url.pathname === "/api/projects" && init?.method === "POST") {
      created.push(JSON.parse(String(init.body)));
      return Promise.resolve(
        Response.json(
          {
            id: 42,
            name: "typo-shop",
            org: { id: 7, name: "Acme" },
            permission: "admin",
            is_unassigned: false,
          },
          { status: 201 },
        ),
      );
    }
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  });

  const onCreated = vi.fn();
  const history = memoryHistory("/app/projects");
  const Router = createRouter({
    history,
    routes: [
      {
        path: "*rest",
        component: () => (
          <main>
            <UnknownProjects
              owners={[{ org: 7, name: "Acme", canCreateProject: true }]}
              onCreated={onCreated}
            />
          </main>
        ),
      },
    ],
  });
  render(() => <Router />);

  const list = page.getByRole("list", { name: "Unknown project names" });
  await expect.element(list).toBeVisible();
  await expect.element(list.getByText("typo-shop")).toBeVisible();
  await expect.element(list.getByText("2 machines")).toBeVisible();
  await expectAccessible();

  await userEvent.click(page.getByRole("button", { name: "Create project" }));
  await expect.poll(() => created).toEqual([{ name: "typo-shop", org_id: 7 }]);
  expect(onCreated).toHaveBeenCalledOnce();
});
