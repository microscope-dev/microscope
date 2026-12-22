import type { Page } from "@playwright/test";

import { type AuthApp, expect, signedIn, test } from "./accounts";
import { expectAccessible, skipServices } from "./support";

test.skip(skipServices, "Hosted dashboards need services");
test.use({ timezoneId: "America/New_York" });

const MINUTE = 60_000;
const NS_PER_MS = 1_000_000n;

const chart = (name: string) => ({
  id: name.toLowerCase(),
  title: name,
  sql: `SELECT time_bucket(ts, '1 minute') AS t, count(*) AS ${name.toLowerCase()} FROM spans GROUP BY t ORDER BY t`,
  view: "bars",
  width: 12,
});

const button = (page: Page, name: string | RegExp) =>
  page.getByRole("button", { name, exact: true });
const plot = (page: Page, name: string) =>
  page.getByRole("region", { name, exact: true }).getByRole("listbox");
const rangeOf = (page: Page) =>
  new URL(page.url()).searchParams.get("range")?.split("-").map(Number) ?? [];

/** Opens a dashboard of two charts, answering each query with a count for every minute asked for. */
async function open(page: Page, app: AuthApp, search = "") {
  await signedIn(page, app);
  const windows: { from: number; to: number }[] = [];
  await page.route("**/api/query/sql", async (route) => {
    const body = route.request().postData() ?? "";
    const bound = (name: string) =>
      BigInt(new RegExp(`"${name}":(\\d+)`, "u").exec(body)?.[1] ?? 0);
    const [from, to] = [bound("from_ns"), bound("to_ns")];
    windows.push({ from: Number(from / NS_PER_MS), to: Number(to / NS_PER_MS) });
    const columns = [
      { name: "t", type: "timestamp" },
      { name: "value", type: "int" },
    ];
    const minute = BigInt(MINUTE) * NS_PER_MS;
    const rows = [];
    for (let at = from - (from % minute); at < to; at += minute) {
      rows.push({ type: "row", values: [String(at), 1 + (rows.length % 5)] });
    }
    const window = { from_ns: String(from), to_ns: String(to) };
    const lines = [{ type: "meta", schema_version: 1, columns, window }, ...rows];
    await route.fulfill({ body: lines.map((line) => JSON.stringify(line)).join("\n") });
  });
  const made = await page.request.post(`${app.origin}/api/dashboards`, {
    data: { version: 1, title: "Traffic", panels: [chart("Requests"), chart("Errors")] },
  });
  expect(made.ok(), await made.text()).toBe(true);
  const id = /(\d+)$/u.exec(made.headers().location ?? "")?.[1];
  await page.goto(`${app.origin}/app/dashboards/${id}${search}`);
  await expect(plot(page, "Errors")).toBeVisible();
  await expect(plot(page, "Requests")).toBeVisible();
  return windows;
}

/** Drags across part of a chart, given as fractions of its width. */
async function drag(
  page: Page,
  name: string,
  from: number,
  to: number,
  during?: () => Promise<void>,
) {
  const box = await plot(page, name).boundingBox();
  if (!box) throw new Error(`No ${name} chart`);
  const y = box.y + box.height / 2;
  await page.mouse.move(box.x + box.width * from, y);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width * to, y, { steps: 5 });
  await during?.();
  await page.mouse.up();
}

const start = Date.UTC(2026, 6, 1, 16);
const hour = `?range=${start}-${start + 60 * MINUTE}`;

test("a typed range is read by every panel in local time, and UTC is one click away", async ({
  page,
  auth,
}) => {
  const windows = await open(page, auth);
  windows.length = 0;
  await page.keyboard.press("t");
  await expect(page.getByRole("combobox", { name: "Type a time" })).toBeFocused();
  await expectAccessible(page);
  await page.keyboard.type("yesterday 2-3pm");
  await page.keyboard.press("Enter");
  await expect(button(page, /^Yesterday 14:00 – 15:00/u)).toBeVisible();
  const [from = 0, to = 0] = rangeOf(page);
  expect(to - from).toBe(60 * MINUTE);
  const hourThere = new Intl.DateTimeFormat("en-US", {
    timeZone: "America/New_York",
    hour: "numeric",
    hourCycle: "h23",
  });
  expect(hourThere.format(from)).toBe("14");
  await expect
    .poll(() => windows)
    .toEqual([
      { from, to },
      { from, to },
    ]);
  const requests = page.getByRole("region", { name: "Requests", exact: true });
  await expect(requests).toContainText(/ · E[SD]T/u);

  await button(page, /^Yesterday/u).click();
  await button(page, "UTC").click();
  await page.keyboard.press("Escape");
  await expect(requests).toContainText(" · UTC");
  await page.reload();
  await expect(requests).toContainText(" · UTC");
  await expect(button(page, /1h UTC$/u)).toBeVisible();
});

test("dragging on one chart zooms them all, and Back and Z both lead out", async ({
  page,
  auth,
}) => {
  const windows = await open(page, auth, hour);
  await expect(button(page, "Wed Jul 1 12:00 – 13:00 1h")).toBeVisible();
  windows.length = 0;
  await drag(page, "Requests", 0.25, 0.5, async () => {
    const shades = page.locator("[class*=shade]");
    await expect(shades).toHaveCount(2);
    for (const shade of await shades.all()) await expect(shade).toBeVisible();
  });
  await expect(page).not.toHaveURL(new RegExp(`${start}-`, "u"));
  const [from = 0, to = 0] = rangeOf(page);
  expect(Math.abs(from - start - 15 * MINUTE)).toBeLessThan(MINUTE);
  expect(Math.abs(to - start - 30 * MINUTE)).toBeLessThan(MINUTE);
  await expect
    .poll(() => windows)
    .toEqual([
      { from, to },
      { from, to },
    ]);
  // The drag did not also choose the bar it ended on.
  await expect(page.getByText("Selected bucket")).toHaveCount(0);

  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`${start}-${start + 60 * MINUTE}`, "u"));
  await expect(button(page, "Wed Jul 1 12:00 – 13:00 1h")).toBeVisible();
  await page.keyboard.press("z");
  await expect(button(page, "Wed Jul 1 11:30 – 13:30 2h")).toBeVisible();
  await page.keyboard.press(",");
  await expect(button(page, "Wed Jul 1 09:30 – 11:30 2h")).toBeVisible();
  await button(page, "Go live").click();
  await expect(button(page, "Last hour")).toBeVisible();
});

test("a selected bucket belongs to its time and returns with it", async ({ page, auth }) => {
  await open(page, auth, hour);
  const selected = page.getByText("Selected bucket");
  await plot(page, "Requests").press("Home");
  await plot(page, "Requests").press("Enter");
  await expect(selected).toBeVisible();
  await page.keyboard.press(",");
  await expect(button(page, "Wed Jul 1 11:00 – 12:00 1h")).toBeVisible();
  await expect(selected).toHaveCount(0);
  await page.goBack();
  await expect(selected).toBeVisible();
  await page.goBack();
  await expect(selected).toHaveCount(0);
  await expect(button(page, "Wed Jul 1 12:00 – 13:00 1h")).toBeVisible();
});

test("an investigation keeps its time and can be zoomed into", async ({ page, auth }) => {
  await open(page, auth, hour);
  await page.getByRole("button", { name: "Save investigation" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Save investigation" }).click();
  await expect(page).toHaveURL(/\/sessions\/\d+$/u);
  await expect(page.getByText("Wed Jul 1 12:00 – 13:00 EDT")).toBeVisible();
  await expect(button(page, "Go live")).toHaveCount(0);
  const reset = button(page, "Reset zoom");
  await expect(reset).toHaveCount(0);
  await drag(page, "Errors", 0.5, 0.75);
  await expect(reset).toBeVisible();
  await expect(page).toHaveURL(/range=\d+-\d+$/u);
  await reset.click();
  await expect(page).toHaveURL(/\/sessions\/\d+$/u);
  await expect(page.getByText("Wed Jul 1 12:00 – 13:00 EDT")).toBeVisible();
});

test("the panel editor shows and changes the dashboard's time", async ({ page, auth }) => {
  const windows = await open(page, auth);
  await button(page, "Edit").click();
  await button(page, "+ Add panel").click();
  const editor = page.getByRole("dialog", { name: "Add panel" });
  const preview = editor.getByRole("region", { name: "Chart" }).getByRole("listbox");
  // The first answer has no log lines, so the new panel draws what it does have.
  await expect(editor.getByRole("radio", { name: "Line", exact: true })).toBeChecked();
  await expect(preview).toBeVisible();
  await expect(editor.getByRole("button", { name: /^(Live|Paused)/u })).toHaveCount(0);

  const asked = windows.length;
  await editor.getByRole("button", { name: /Last hour/u }).click();
  const choices = page.getByRole("dialog", { name: "Choose a time range" });
  await expect(choices.getByRole("combobox")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(choices).toBeHidden();
  await expect(editor).toBeVisible();

  await editor.getByRole("button", { name: /Last hour/u }).click();
  await page.keyboard.type("15m");
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(/range=15m/u);
  await expect(editor.getByRole("status")).toContainText(/^1[56] rows/u);
  // Both charts on the dashboard and the preview.
  await expect.poll(() => windows.length).toBe(asked + 3);
  for (const { from, to } of windows.slice(asked)) expect(to - from).toBe(15 * MINUTE);

  await editor.getByLabel("Panel title").fill("Traffic lately");
  await editor.getByRole("tab", { name: "Tables" }).click();
  await expect(editor.getByRole("button", { name: /^severity/u })).toBeVisible();
  await expectAccessible(page);
  page.once("dialog", (dialog) => dialog.dismiss());
  await page.keyboard.press("Escape");
  await expect(editor).toBeVisible();
  await button(page, "Apply").click();
  await expect(editor).toHaveCount(0);
  await expect(plot(page, "Traffic lately")).toBeVisible();
  await expect(page).toHaveURL(/range=15m/u);
});

test("the panel editor fits a phone", async ({ page, auth }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await open(page, auth);
  await button(page, "Edit").click();
  await button(page, "+ Add panel").click();
  const editor = page.getByRole("dialog", { name: "Add panel" });
  const sql = editor.getByLabel("SQL", { exact: true });
  await expect(sql).toBeInViewport({ ratio: 1 });
  await editor.getByRole("tab", { name: "Tables" }).click();
  await expect(sql).toBeInViewport({ ratio: 1 });
  await expect(editor.getByRole("button", { name: /^severity/u })).toBeInViewport();
  await editor.getByRole("button", { name: "Chart", exact: true }).click();
  await expect(editor.getByRole("combobox", { name: "Time" })).toBeInViewport();
  await expect(editor.getByRole("region", { name: "Chart" }).getByRole("listbox")).toBeInViewport();
  expect(await editor.evaluate((dialog) => dialog.scrollWidth)).toBe(390);
  await expectAccessible(page);
});
