import { afterEach, expect, test, vi } from "vitest";
import { page } from "vitest/browser";

import checkout from "../src/dashboards/checkout.json";
import type { Dashboard, Rows } from "../src/dashboards/model";
import { exampleJson, latencyBudget, packageDigest, prepare } from "../src/dashboards/packages";
import { Install } from "../src/dashboards/packages/Install";
import { render } from "./render";

afterEach(() => vi.unstubAllGlobals());

test("preview alone doesn't approve, and applying preserves SQL and mappings", async () => {
  const change = vi.fn();
  const root = render(() => (
    <Install dashboard={checkout as Dashboard} local={false} change={change} />
  ));
  root.querySelector("summary")?.click();
  expect(root.textContent).not.toContain("Choose view directory");
  await page.getByRole("button", { name: "Preview latency budget" }).click();
  const digest = await packageDigest(exampleJson);
  await expect.poll(() => root.querySelector("code")?.textContent).toBe(digest);
  const result: Rows = {
    kind: "rows",
    columns: [
      { name: "t", type: "timestamp" },
      { name: "ms", type: "float" },
    ],
    rows: [[0, 200]],
    truncated: false,
  };
  const view = { mark: latencyBudget.id, digest, above: 200, fields: { time: "t", value: "ms" } };
  expect(() => prepare(view, result, 500, 0, 216)).toThrow(/not approved/u);
  expect(change).not.toHaveBeenCalled();
  expect(root.textContent).not.toContain("use on Recent logs");
  await page.getByRole("button", { name: /Approve and use on Mean latency/u }).click();
  await expect.poll(() => change.mock.calls.length).toBe(1);
  expect(change).toHaveBeenCalledWith({
    ...checkout,
    panels: [{ ...checkout.panels[0], view }, ...checkout.panels.slice(1)],
  });
  expect(prepare(view, result, 500, 0, 216).code.digest).toBe(digest);
});

test("directory preview refuses changed bytes even when the manifest ID is unchanged", async () => {
  const change = vi.fn();
  const bytes = exampleJson + "\n";
  const getFileHandle = vi.fn((name: string) => ({
    getFile: () => new File([bytes], name),
  }));
  vi.stubGlobal("showDirectoryPicker", () => ({ name: "views", getFileHandle }));
  const root = render(() => <Install dashboard={checkout as Dashboard} local change={change} />);
  root.querySelector("summary")?.click();
  await page.getByRole("button", { name: "Choose view directory" }).click();
  await expect.poll(() => root.querySelector("code")?.textContent).toBe(await packageDigest(bytes));
  expect(getFileHandle).toHaveBeenCalledWith("microscope-view.json");
  expect(root.textContent).toContain("cannot run");
  expect(root.textContent).not.toContain("Approve and use");
  await page.getByRole("button", { name: "Stop watching" }).click();
  expect(root.querySelector("code")).toBeNull();
  expect(change).not.toHaveBeenCalled();
});
