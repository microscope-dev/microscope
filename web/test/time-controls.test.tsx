import { createSignal } from "solid-js";
import { expect, test, vi } from "vitest";
import { page } from "vitest/browser";

import type { Scope } from "../src/dashboards/sql";
import { TimeControls } from "../src/fleet/TimeControls";
import { render } from "./render";

const button = (name: string | RegExp) => page.getByRole("button", { name });

function setup(initial: Scope) {
  const [scope, change] = createSignal(initial);
  const [live, follow] = createSignal(initial.fromNs === undefined);
  const refresh = vi.fn();
  render(() => (
    <TimeControls scope={scope()} change={change} live={live()} follow={follow} refresh={refresh} />
  ));
  return { scope, live, refresh };
}

test("stepping pins adjacent windows and Live restores the chosen duration", async () => {
  const { scope, live, refresh } = setup({ org: 3, service: "api", seconds: 3600 });
  await button("Last hour").click();
  await page.getByRole("menuitemradio", { name: "Last 5 min" }).click();
  expect(live()).toBe(true);
  await button("Previous window").click();
  expect(live()).toBe(false);
  const end = scope().toNs;
  expect(BigInt(end ?? 0) - BigInt(scope().fromNs ?? 0)).toBe(300_000_000_000n);
  expect(scope().seconds).toBeUndefined();
  await button("Next window").click();
  expect(scope().fromNs).toBe(end);
  await button("Live").click();
  expect(scope()).toEqual({ org: 3, service: "api", seconds: 300 });
  await button("Live · 5s").click();
  expect(live()).toBe(false);
  await button("Refresh").click();
  expect(refresh).toHaveBeenCalledOnce();
});

test("custom ranges validate UTC inputs before pausing and preserve milliseconds", async () => {
  const { scope, live } = setup({ org: 4, seconds: 3600 });
  await button("Last hour").click();
  await page.getByRole("menuitem", { name: "Custom range…" }).click();
  const from = page.getByLabelText("From").element() as HTMLInputElement;
  const to = page.getByLabelText("To").element() as HTMLInputElement;
  expect(to.valueAsNumber - from.valueAsNumber).toBe(3600000);
  from.value = to.value = "2026-01-01T00:00:00.001";
  await button("Apply range").click();
  expect(page.getByRole("alert").element().textContent).toContain("after");
  expect(live()).toBe(true);
  to.value = "2026-01-01T00:00:00.002";
  await button("Apply range").click();
  expect(live()).toBe(false);
  expect(scope()).toEqual({ org: 4, fromNs: "1767225600001000000", toNs: "1767225600002000000" });
  await button("Live").click();
  expect(scope()).toEqual({ org: 4, seconds: 1 });
});

test("a shift cannot cross the epoch and Live cannot emit a ten-digit seconds URL", async () => {
  const { scope } = setup({ org: 5, fromNs: "0", toNs: "1000000001000000000" });
  expect(button("Previous window").element()).toBeDisabled();
  await button("Live").click();
  expect(scope()).toEqual({ org: 5, seconds: 3600 });
});
