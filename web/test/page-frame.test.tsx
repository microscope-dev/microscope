import { createRouter, memoryHistory } from "@solidjs/router";
import { expect, test } from "vitest";
import { page } from "vitest/browser";

import { Page, type PageHeaderProps } from "../src/ui/PageFrame";
import { expectAccessible, render } from "./render";

const LONG = "a-very-long-machine-name-that-nobody-would-choose-but-a-cloud-might";

function mount(props: PageHeaderProps & { width?: "form" }) {
  const Router = createRouter({
    history: memoryHistory("/app/machines?q=web"),
    routes: [
      {
        path: "*all",
        component: () => (
          <main>
            <Page
              {...props}
              tabs={{
                label: "Machine pages",
                items: [
                  { href: "/app/machines/1", label: "Overview", current: true },
                  { href: "/app/machines/1/events", label: "Events", current: false },
                ],
              }}
            >
              <p>Content</p>
            </Page>
          </main>
        ),
      },
    ],
  });
  render(() => <Router>{(section) => section.children}</Router>);
}

test("one line says where the page is, what it is, and what it can do", async () => {
  await page.viewport(1440, 900);
  mount({
    parents: [{ label: "Machines", href: "/app/machines" }],
    title: "edge-1",
    badge: "Online",
    actions: <button type="button">Revoke</button>,
  });
  const title = page.getByRole("heading", { level: 1 });
  await expect.element(title).toBeVisible();
  expect(title.element().textContent).toBe("edge-1");
  const parent = page
    .getByRole("navigation", { name: "Breadcrumb" })
    .getByRole("link", { name: "Machines" });
  // The router would mark it, since it leads to the path this page is on.
  await expect.element(parent).toHaveAttribute("aria-current", "false");
  const middle = (each: Element) => {
    const { top, bottom } = each.getBoundingClientRect();
    return (top + bottom) / 2;
  };
  for (const each of [parent, page.getByText("Online"), page.getByRole("button")]) {
    expect(Math.abs(middle(each.element()) - middle(title.element()))).toBeLessThan(2);
  }
  await expect
    .element(page.getByRole("link", { name: "Overview" }))
    .toHaveAttribute("aria-current", "page");
  await expectAccessible();
});

test("a page with no parents has no breadcrumb", async () => {
  mount({ title: "Machines" });
  await expect.element(page.getByRole("heading", { name: "Machines" })).toBeVisible();
  await expect
    .element(page.getByRole("navigation", { name: "Breadcrumb" }))
    .not.toBeInTheDocument();
});

test("long names wrap on a phone instead of scrolling the page", async () => {
  await page.viewport(390, 844);
  mount({
    parents: [{ label: LONG, href: "/app/machines" }],
    title: LONG,
    actions: <button type="button">Revoke</button>,
  });
  await expect.element(page.getByRole("heading", { name: LONG })).toBeVisible();
  const { scrollWidth, clientWidth } = document.documentElement;
  expect(scrollWidth).toBeLessThanOrEqual(clientWidth);
});

test("forms stop at a readable width and tabs do not", async () => {
  await page.viewport(1440, 900);
  mount({ title: "Settings", width: "form" });
  const content = page.getByText("Content");
  await expect.element(content).toBeVisible();
  expect(content.element().getBoundingClientRect().width).toBe(900);
  const tabs = page.getByRole("navigation", { name: "Machine pages" }).element();
  expect(tabs.getBoundingClientRect().width).toBeGreaterThan(1300);
});
