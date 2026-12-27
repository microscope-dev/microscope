import { execFile } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { promisify } from "node:util";

import type { Locator, Page } from "@playwright/test";

import { encodeSimpleAnswer, staticVisualizerWasm } from "../test/wasm-fixtures";
import { capture, drop, expect, localApp, microscopeBinary, root, test } from "./support";

const head = capture("shop-head.usprof");
const base = capture("shop-base.usprof");
const panel = (page: Page, name: string) => page.getByRole("region", { name, exact: true });

/** The listbox exposes only the active row, even for a very large profile. */
async function select(box: Locator, pattern: RegExp) {
  const row = box.getByRole("option");
  await box.press("Home");
  const count = Number(await row.getAttribute("aria-setsize"));
  for (let i = 1; i < count && !pattern.test((await row.textContent()) ?? ""); i++) {
    await box.press("ArrowDown");
  }
  await expect(row).toHaveText(pattern);
  await box.press("Enter");
}

test("two command-line captures show both costs and the selected stack", async ({ page }) => {
  const app = await localApp([base, head]);
  try {
    await page.goto(app.control);
    await expect(page).toHaveURL(`${app.origin}/app/dashboards/local`);
    await expect(page.getByRole("heading", { name: "Profile comparison" })).toBeVisible();
    await expect(panel(page, "Change by stack").getByRole("listbox")).toBeVisible();
    await panel(page, "Change by function").getByRole("listbox").press("Enter");
    const detail = panel(page, "Profile details");
    await expect(detail).toContainText("shop-head.usprof compared with shop-base.usprof");
    await expect(detail).toContainText(/Self .*Inclusive .*Baseline/u);
    await expect(detail.getByRole("list", { name: "Selected stack" })).toBeVisible();
    await expect(detail.getByRole("link", { name: "Start debugging" })).toHaveAttribute(
      "href",
      "/app/debug/start",
    );
  } finally {
    await app.stop();
  }
});

test("the library opens a dropped capture without an upload, then replaces it with a pair", async ({
  page,
  local,
}) => {
  await page.goto(local.control);
  await page.goto(`${local.origin}/app/dashboards`);
  const requests: string[] = [];
  page.on("request", (r) => {
    if (r.url().includes("/api/captures")) requests.push(r.url());
  });
  await drop(page, [{ name: "shop-head.usprof", bytes: await readFile(head) }], "[data-dropzone]");
  await expect(panel(page, "Inclusive CPU").getByRole("listbox")).toBeVisible();
  await page.getByLabel("Open captures").setInputFiles([base, head]);
  await expect(panel(page, "Change by stack").getByRole("listbox")).toBeVisible();
  await expect(panel(page, "Inclusive CPU")).toHaveCount(0);
  expect(requests).toEqual([]);
});

test("function drill-down shows callers, callees, threads and line costs even for missing source", async ({
  page,
}) => {
  const dir = await mkdtemp(path.join(tmpdir(), "microscope-shop-"));
  try {
    const lines = Array.from({ length: 70 }, (_, i) => `step_${i + 1}();`);
    lines[27] = "let request = serde_json::from_slice(body)?;";
    await mkdir(path.join(dir, "src"));
    await writeFile(path.join(dir, "src/shop.rs"), lines.join("\n"));
    const app = await localApp([head], { cwd: dir });
    try {
      await page.goto(app.control);
      const functions = panel(page, "Self CPU").getByRole("listbox");
      await select(functions, /parse_json/u);
      const detail = panel(page, "Profile details");
      await expect(
        detail.getByRole("region", { name: /Callers and callees of parse_json/u }),
      ).toBeVisible();
      const source = detail.getByRole("region", { name: /Source of .*shop\.rs/u });
      await expect(
        source.getByRole("listitem").filter({ hasText: "serde_json::from_slice" }),
      ).toHaveAttribute("data-hot", "");
      const thread = detail.getByLabel("Thread in shop-head.usprof");
      await thread.selectOption({ index: 1 });
      await expect(thread).not.toHaveValue("");
      await select(functions, /alloc/u);
      const missing = detail.getByRole("region", { name: /gone\.rs$/u });
      await expect(missing).toContainText("does not exist on this machine");
      await expect(missing.getByRole("listitem")).toHaveCount(2);
    } finally {
      await app.stop();
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

/** Record the checkout fixture's telemetry into a new directory. */
async function recordCheckout() {
  const dir = await mkdtemp(path.join(tmpdir(), "microscope-checkout-"));
  const env = { ...process.env };
  delete env.OTEL_EXPORTER_OTLP_ENDPOINT;
  await promisify(execFile)(
    microscopeBinary,
    [
      "run",
      "-o",
      dir,
      "--",
      "python3",
      "-B",
      path.join(root, "tests/fixtures/telemetry/python/checkout.py"),
    ],
    { env },
  );
  return dir;
}

test("Control+Enter runs the panel's SQL without inserting a newline", async ({ page }) => {
  test.setTimeout(30_000);
  const dir = await recordCheckout();
  try {
    const app = await localApp(["--run", dir], { cwd: dir });
    try {
      await page.goto(app.control);
      await expect(page.getByRole("heading", { name: "Service health" })).toBeVisible();
      await expect(panel(page, "Request waterfall")).toContainText("4 rows");
      const logs = panel(page, "Recent logs");
      await expect(logs).toContainText("4 rows");
      await logs.getByRole("button", { name: "Edit panel" }).click();
      const editor = page.getByRole("dialog", { name: "Edit panel" });
      const rows = editor.getByRole("table").locator("tbody tr");
      await expect(rows).toHaveCount(4);
      const sql = editor.getByLabel("SQL", { exact: true });
      await sql.click();
      await page.keyboard.press("ControlOrMeta+a");
      const query = "SELECT ts, severity, body FROM logs ORDER BY ts DESC LIMIT 2";
      await page.keyboard.type(query);
      // The last answer stays, dimmed, until the new query runs.
      await expect(rows).toHaveCount(4);
      const lines = sql.locator(".cm-line");
      const typed = await lines.allTextContents();
      expect(typed[0]).toBe(query);
      await page.keyboard.press("Control+Enter");
      await expect(rows).toHaveCount(2);
      await expect(editor.getByRole("status")).toContainText("2 rows in");
      await expect(lines).toHaveText(typed);
      await expect(sql).toBeFocused();
    } finally {
      await app.stop();
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("a recorded checkout stays offline from bucket to trace to stack and JSON export", async ({
  page,
}) => {
  test.setTimeout(30_000);
  const dir = await recordCheckout();
  try {
    const views = path.join(dir, ".microscope/views");
    await mkdir(views, { recursive: true });
    const makeBudgetWasm = (caption: string, range: [bigint, bigint]) =>
      staticVisualizerWasm(
        "team/latency-budget",
        encodeSimpleAnswer({
          width: 400,
          height: 216,
          caption,
          marks: [
            {
              kind: "rect",
              x: 0,
              y: 0,
              w: 400,
              h: 216,
              showsTime: range,
            },
            { kind: "rect", x: 0, y: 0, w: 130, h: 100, select: "rows[0]" },
            { kind: "rect", x: 130, y: 0, w: 130, h: 100, select: "rows[1]" },
            { kind: "rect", x: 260, y: 0, w: 140, h: 100, select: "rows[2]" },
          ],
        }),
      );
    const nowMin = BigInt(Math.floor(Date.now() / 60_000) * 60_000 - 120_000) * 1_000_000n;
    const file = path.join(views, "budget.wasm");
    await writeFile(file, makeBudgetWasm("1 over 200 ms", [nowMin, nowMin + 180_000_000_000n]));
    const app = await localApp(
      ["--run", dir, "--dashboard", path.join(root, "web/test/fixtures/checkout.json")],
      { cwd: dir },
    );
    try {
      const external: string[] = [];
      await page.route("**/*", async (route) => {
        const url = new URL(route.request().url());
        if (url.origin === app.origin || !url.protocol.startsWith("http")) await route.continue();
        else {
          external.push(url.origin);
          await route.abort();
        }
      });
      await page.goto(app.control);
      const latency = panel(page, "Mean latency (ms)");
      const logs = panel(page, "Recent logs");
      const spans = panel(page, "Request waterfall");
      const cpu = panel(page, "Nearby CPU");
      await expect(latency).toContainText("3 rows");
      await expect(logs).toContainText("4 rows");
      await expect(spans).toContainText("4 rows");
      await expect(cpu.getByRole("listbox")).toBeVisible();
      await page.getByRole("button", { name: "Edit", exact: true }).click();
      const editor = page.getByRole("dialog", { name: "Edit dashboard" });
      await editor
        .getByRole("group", { name: "Mean latency (ms)" })
        .getByRole("button", { name: "Edit panel" })
        .click();
      // Opening the panel previews its saved query.
      await expect(editor.getByRole("table").locator("tbody tr")).toHaveCount(3);
      await editor.getByRole("button", { name: "More" }).click();
      await editor.getByRole("menuitem", { name: "Explain" }).click();
      await expect(
        editor
          .locator("pre")
          .filter({ hasText: /metrics/iu })
          .first(),
      ).toBeVisible();
      await editor.getByRole("tab", { name: "Results" }).click();
      await editor.getByRole("button", { name: "Run", exact: true }).click();
      await expect(editor.getByRole("table").locator("tbody tr")).toHaveCount(3);
      await editor.getByLabel("Panel title").fill("Checkout latency");
      await editor.getByRole("button", { name: "Cancel" }).click();
      await editor.getByRole("button", { name: "Cancel" }).click();
      await expect(latency).toBeVisible();
      await select(latency.getByRole("listbox"), /ms: 0\b/u);
      await expect(logs).toContainText("No data in this selection");
      await page.getByRole("button", { name: "Back", exact: true }).click();
      await expect(logs).toContainText("4 rows");
      await expect(spans).toContainText("4 rows");
      await select(logs.getByRole("listbox"), /trace_id: 0123456789abcdef/u);
      await expect(logs).toContainText("2 rows");
      await select(spans.getByRole("listbox"), /name: POST \/checkout/u);
      await expect(page.getByText("CPU near checkout (time overlap only)")).toBeVisible();
      await cpu.getByRole("listbox").press("Enter");
      await expect(panel(page, "Profile details")).toContainText("Inclusive");
      await page.getByRole("button", { name: "Back", exact: true }).click();
      await expect(page.getByText(/^Trace 012345/u)).toBeVisible();
      await latency.getByRole("button", { name: "Edit panel" }).click();
      const direct = page.getByRole("dialog", { name: "Edit panel" });
      await direct.getByText("team/latency-budget", { exact: true }).click();
      await direct.getByRole("button", { name: "Apply" }).click();
      await expect(direct).toHaveCount(0);
      await expect(latency.getByRole("listbox")).toHaveAccessibleName("1 over 200 ms");
      const firstRowText =
        (await latency.getByRole("listbox").getByRole("option").textContent()) ?? "";
      const tsMatch = /t:\s*(\S+?)(?:,|$)/u.exec(firstRowText);
      const fromNs = tsMatch?.[1] ? BigInt(Date.parse(tsMatch[1])) * 1_000_000n : nowMin;
      await writeFile(file, makeBudgetWasm("1 above 200 ms", [fromNs, fromNs + 180_000_000_000n]));
      await expect(latency.getByRole("listbox")).toHaveAccessibleName("1 above 200 ms");
      const box = await latency.getByRole("listbox").boundingBox();
      if (!box) throw new Error("Missing latency chart");
      await page.mouse.move(box.x + 2, box.y + box.height / 2);
      await page.mouse.down();
      await page.mouse.move(box.x + box.width / 3, box.y + box.height / 2, { steps: 5 });
      await page.mouse.up();
      await expect(latency).toContainText("1 rows");
      await page.getByRole("button", { name: "Reset zoom" }).click();
      await expect(latency).toContainText("3 rows");
      const download = page.waitForEvent("download");
      await page.getByRole("button", { name: "Export JSON" }).click();
      const exported = await readFile(await (await download).path(), "utf8");
      expect(exported).toContain("latency-budget");
      expect(exported).not.toContain("microscope.draw");
      expect(exported).not.toContain("0123456789abcdef");
      expect(external).toEqual([]);
    } finally {
      await app.stop();
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
