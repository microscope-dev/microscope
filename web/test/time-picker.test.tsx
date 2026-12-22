import { createSignal } from "solid-js";
import { beforeEach, expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import { pageCommands } from "../src/shell/pageCommands";
import { midnight, rangeText, step } from "../src/time/range";
import { TimePicker } from "../src/time/TimePicker";
import { localName, LOCAL, setUtc, UTC, utc } from "../src/time/zone";
import type { TimeRange } from "../src/url";
import { act, expectAccessible, render } from "./render";

const HOUR = 3_600_000;
const hour: TimeRange = { kind: "relative", seconds: 3600 };

const button = (name: string | RegExp) => page.getByRole("button", { name, exact: true });
const trigger = () =>
  page.getByRole("button", { expanded: false }).or(page.getByRole("button", { expanded: true }));
const panel = () => page.getByRole("dialog", { name: "Choose a time range" });
const box = () => page.getByRole("combobox", { name: "Type a time" });
const options = () => page.getByRole("option");
const field = (name: string) => page.getByLabelText(name, { exact: true });
const day = (ms: number) => panel().element().querySelector<HTMLElement>(`[data-day="${ms}"]`);

function setup(initial: TimeRange = hour) {
  const [range, setRange] = createSignal(initial);
  const [paused, pause] = createSignal<number | null>(null);
  const changes: TimeRange[] = [];
  const change = (next: TimeRange) => {
    changes.push(next);
    setRange(next);
  };
  render(() => <TimePicker range={range()} change={change} paused={paused()} pause={pause} />);
  return { range, paused, changes };
}

async function open() {
  await trigger().click();
  await expect.element(box()).toHaveFocus();
}

beforeEach(async () => {
  await page.viewport(1200, 800);
  setUtc(true);
});

test("a quick pick applies in two clicks and marks itself the next time", async () => {
  const { range } = setup();
  await open();
  await page.getByRole("option", { name: "Last 15 min 15m" }).click();
  expect(range()).toEqual({ kind: "relative", seconds: 900 });
  await expect.element(panel()).not.toBeInTheDocument();
  await expect.element(trigger()).toHaveTextContent("Last 15 min UTC");
  await open();
  await expect
    .element(page.getByRole("option", { name: "Last 15 min 15m" }))
    .toHaveAttribute("aria-selected", "true");
  await page.getByRole("option", { name: "Today" }).click();
  expect(range()).toEqual({ kind: "today" });
});

test("typing a time shows it everywhere, and Enter applies it", async () => {
  const { range } = setup();
  await open();
  await userEvent.type(box(), "yesterday 2-3pm");
  await expect.element(options()).toHaveTextContent("Yesterday 14:00 – 15:00");
  const start = midnight(Date.now(), UTC, -1);
  expect((field("From").element() as HTMLInputElement).value).toMatch(/ 14:00$/u);
  expect((field("To").element() as HTMLInputElement).value).toMatch(/ 15:00$/u);
  expect(day(start)).toHaveAttribute("aria-pressed", "true");
  await userEvent.keyboard("{Enter}");
  expect(range()).toEqual({
    kind: "absolute",
    startMs: start + 14 * HOUR,
    endMs: start + 15 * HOUR,
  });
  await expect.element(trigger()).toHaveTextContent("Yesterday 14:00 – 15:00 1h UTC");
  await expect.element(trigger()).toHaveFocus();
});

test("arrow keys move through what matches", async () => {
  const { range } = setup();
  await open();
  await userEvent.type(box(), "45");
  await expect.element(options().nth(0)).toHaveAttribute("aria-selected", "true");
  expect(
    options()
      .elements()
      .map((each) => each.firstChild?.textContent),
  ).toEqual(["Last 45 min", "Last 45 hours", "Last 45 days"]);
  await userEvent.keyboard("{ArrowUp}");
  await expect.element(options().nth(2)).toHaveAttribute("aria-selected", "true");
  await userEvent.keyboard("{ArrowDown}{ArrowDown}");
  const picked = options().nth(1);
  await expect.element(picked).toHaveAttribute("aria-selected", "true");
  await expect.element(box()).toHaveAttribute("aria-activedescendant", picked.element().id);
  await userEvent.keyboard("{Enter}");
  expect(range()).toEqual({ kind: "relative", seconds: 45 * 3600 });
});

test("text that is no time says so and changes nothing", async () => {
  const { changes } = setup();
  await open();
  await userEvent.type(box(), "gibberish");
  await expect.element(page.getByRole("status")).toHaveTextContent("Unknown time");
  await userEvent.keyboard("{Enter}");
  await userEvent.fill(box(), "2099-01-01");
  await expect.element(page.getByRole("status")).toHaveTextContent("In the future");
  await userEvent.keyboard("{Escape}");
  await expect.element(panel()).not.toBeInTheDocument();
  expect(changes).toEqual([]);
  // It opens fresh, not with the old text.
  await open();
  await expect.element(box()).toHaveValue("");
});

test("two clicks in the calendar choose whole days, in either order", async () => {
  const now = Date.now();
  const { range } = setup();
  await open();
  // The month before this one, where every day can be chosen.
  await button("Previous month").click();
  const { year, month } = UTC.parts(now);
  const at = (date: number) => UTC.at(year, month - 1, date);
  day(at(17))?.click();
  await expect.poll(() => day(at(17))?.ariaPressed).toBe("true");
  expect((field("From").element() as HTMLInputElement).value).toBe(
    (field("To").element() as HTMLInputElement).value,
  );
  day(at(10))?.click();
  await expect.poll(range).toEqual({ kind: "absolute", startMs: at(10), endMs: at(18) });
});

test("the calendar has no future and moves with the arrow keys across months", async () => {
  const now = Date.now();
  setup({ kind: "today" });
  await open();
  await expect.element(button("Next month")).toBeDisabled();
  const today = midnight(now, UTC);
  expect(day(today)).toHaveAttribute("aria-current", "date");
  const tomorrow = day(midnight(now, UTC, 1));
  if (tomorrow) {
    expect(tomorrow).toBeDisabled();
  }
  day(today)?.focus();
  await userEvent.keyboard("{ArrowRight}");
  expect(document.activeElement).toBe(day(today));
  for (let week = 1; week <= 5; week++) {
    await userEvent.keyboard("{ArrowUp}");
    expect(document.activeElement).toBe(day(midnight(now, UTC, -7 * week)));
  }
  await expect.element(button("Next month")).toBeEnabled();
});

test("From and To take the same text as the box and explain what is wrong", async () => {
  const { range, changes } = setup();
  await open();
  const start = midnight(Date.now(), UTC, -1);
  await userEvent.fill(field("From"), "yesterday 9am");
  await userEvent.fill(field("To"), "nonsense");
  await button("Apply").click();
  const to = field("To").element() as HTMLInputElement;
  expect(to.validationMessage).toBe("Unknown time");
  await userEvent.fill(field("To"), "yesterday 8am");
  await button("Apply").click();
  expect(to.validationMessage).toBe("Choose an end after the start");
  expect(changes).toEqual([]);
  // A time alone is on From's day.
  await userEvent.fill(field("To"), "10:30");
  await userEvent.keyboard("{Enter}");
  expect(range()).toEqual({
    kind: "absolute",
    startMs: start + 9 * HOUR,
    endMs: start + 10.5 * HOUR,
  });
});

test("the zone switch rereads the range and is remembered", async () => {
  setUtc(false);
  setup();
  await expect.element(trigger()).toHaveTextContent("Last hour");
  await open();
  await expect
    .element(button(`Local (${localName(Date.now())})`))
    .toHaveAttribute("aria-pressed", "true");
  await userEvent.type(box(), "yesterday");
  expect(day(midnight(Date.now(), LOCAL, -1))).not.toBeNull();
  await button("UTC").click();
  expect(utc()).toBe(true);
  expect(localStorage.getItem("microscope-utc")).toBe("true");
  await expect.poll(() => day(midnight(Date.now(), UTC, -1))).not.toBeNull();
  await expect.element(trigger()).toHaveTextContent("Last hour UTC");
});

test("Live pauses where it is and picks up again", async () => {
  const { range, paused } = setup();
  await expect.element(button("Live")).toHaveAttribute("aria-pressed", "true");
  await button("Live").click();
  const at = paused();
  expect(at).toBeCloseTo(Date.now(), -4);
  await expect.element(button(/^Paused \d\d:\d\d:\d\d$/u)).toHaveAttribute("aria-pressed", "false");
  await expect.element(trigger()).toHaveTextContent("Last hour UTC");
  await button("Earlier").click();
  // Stepping starts from where it stopped.
  expect(range()).toEqual(step(hour, -1, at ?? 0, UTC));
  await button("Go live").click();
  expect(range()).toEqual(hour);
});

test("Go live returns to the last live range", async () => {
  const { range } = setup({ kind: "relative", seconds: 900 });
  await button("Earlier").click();
  await button("Earlier").click();
  expect(range().kind).toBe("absolute");
  await button("Go live").click();
  expect(range()).toEqual({ kind: "relative", seconds: 900 });
});

test("Later stops at now", async () => {
  const { range } = setup();
  await expect.element(button("Later")).toBeDisabled();
  await button("Earlier").click();
  await button("Later").click();
  expect(range()).toEqual(hour);
});

test("keys work anywhere on the page but in text", async () => {
  const { range, paused } = setup();
  await userEvent.keyboard("t");
  await expect.element(box()).toHaveFocus();
  // These are text here.
  await userEvent.keyboard("zl,.");
  await expect.element(box()).toHaveValue("zl,.");
  await userEvent.keyboard("{Escape}");
  await expect.element(panel()).not.toBeInTheDocument();
  expect(range()).toEqual(hour);
  expect(paused()).toBeNull();

  await userEvent.keyboard("l");
  expect(paused()).not.toBeNull();
  await userEvent.keyboard("l");
  expect(paused()).toBeNull();
  await userEvent.keyboard("z");
  expect(range()).toEqual({ kind: "relative", seconds: 21_600 });
  await userEvent.keyboard(",");
  expect(range().kind).toBe("absolute");
  await userEvent.keyboard(".");
  expect(range()).toEqual({ kind: "relative", seconds: 21_600 });
  await userEvent.keyboard("{Control>}z{/Control}");
  expect(range()).toEqual({ kind: "relative", seconds: 21_600 });
});

test("a range can be typed without waiting for the panel", () => {
  const { range } = setup();
  const press = (key: string) =>
    document.activeElement?.dispatchEvent(
      new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }),
    );
  // All in one task, faster than anyone types.
  act(() => press("t"));
  const input = box().element() as HTMLInputElement;
  expect(document.activeElement).toBe(input);
  act(() => {
    input.value = "45m";
    input.dispatchEvent(new InputEvent("input", { bubbles: true }));
  });
  act(() => press("Enter"));
  expect(range()).toEqual({ kind: "relative", seconds: 2700 });
});

test("the command palette lists every action with its key", () => {
  setup();
  const listed = pageCommands().map(({ title, shortcut }) => [title, shortcut]);
  expect(listed).toEqual([
    ["Change time range", "T"],
    ["Show earlier", ","],
    ["Show later", "."],
    ["Zoom out", "Z"],
    ["Show times in local time", undefined],
    ["Pause or go live", "L"],
  ]);
  act(() =>
    pageCommands()
      .find(({ id }) => id === "time.zone")
      ?.run(),
  );
  expect(utc()).toBe(false);
});

test.each([
  ["desktop", 1200],
  ["phone", 390],
])("the panel keeps one height on a %s, whatever is in it", async (_, width) => {
  await page.viewport(width, 900);
  setup();
  await open();
  const size = () => {
    const { width: across, height } = panel().element().getBoundingClientRect();
    return [Math.round(across), Math.round(height)];
  };
  const before = size();
  expect(before[0]).toBeLessThanOrEqual(width);
  for (const text of ["45", "garbage", "2099-01-01", "dec 18 14:00 to dec 19 9am", "a", ""]) {
    await userEvent.fill(box(), text);
    expect(size(), text).toEqual(before);
  }
  for (let month = 0; month < 12; month++) {
    await button("Previous month").click();
    expect(size()).toEqual(before);
  }
  const { scrollWidth, clientWidth } = panel().element();
  expect(scrollWidth).toBe(clientWidth);
  expect(document.documentElement.scrollWidth).toBeLessThanOrEqual(width);
});

test("a phone lists quick picks above the calendar, big enough to tap", async () => {
  await page.viewport(390, 844);
  setup();
  await open();
  const picks = options().elements();
  const top = (element: Element | null) => element?.getBoundingClientRect().top ?? 0;
  expect(top(picks.at(-1) ?? null)).toBeLessThan(top(field("From").element()));
  const columns = new Set(picks.map((each) => Math.round(each.getBoundingClientRect().left)));
  expect(columns.size).toBe(2);
});

test("has no accessibility problems, open or closed, in either state", async () => {
  setup();
  await expectAccessible();
  await open();
  await expectAccessible();
  await userEvent.type(box(), "yesterday");
  await expectAccessible();
  await userEvent.fill(box(), "nope");
  await expectAccessible();
  await userEvent.keyboard("{Escape}");
  await button("Earlier").click();
  await expectAccessible();
});

test("labels follow the zone", async () => {
  const start = Date.UTC(2026, 6, 1, 12);
  const range: TimeRange = { kind: "absolute", startMs: start, endMs: start + HOUR };
  setup(range);
  await expect.element(trigger()).toHaveTextContent(`${rangeText(range, Date.now(), UTC)} 1h UTC`);
  act(() => setUtc(false));
  await expect.element(trigger()).toHaveTextContent(`${rangeText(range, Date.now(), LOCAL)} 1h`);
});
