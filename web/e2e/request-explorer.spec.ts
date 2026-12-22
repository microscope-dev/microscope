import { expect, signedIn, test } from "./accounts";
import { orgByApi, projectByApi } from "./orgs";
import { skipServices, unique } from "./support";

test.skip(skipServices, "Hosted request exploration needs services");

test("dragging over requests zooms the page, and Back undoes each step", async ({ page, auth }) => {
  await signedIn(page, auth);
  const org = await orgByApi(page, auth, unique("Requests "));
  const project = await projectByApi(page, auth, org, "orders");
  const trace = "abcdef0123456789abcdef0123456789";
  const span = "abcdef0123456789";
  const start = 1797880000000;
  const ts = String(BigInt(start + 5000) * 1000000n);
  const reads: string[] = [];
  await page.route("**/api/query/sql", async (route) => {
    const { sql, trace_id } = route.request().postDataJSON();
    // Parsed as text, since a double would round nanoseconds.
    const bound = (name: string) =>
      BigInt(new RegExp(`"${name}":(\\d+)`, "u").exec(route.request().postData() ?? "")?.[1] ?? 0);
    const [from, to] = [bound("from_ns"), bound("to_ns")];
    if (!sql.includes("FROM spans")) return route.continue();
    if (trace_id) reads.push(trace_id);
    const rows = trace_id
      ? [
          [
            ts,
            350000000,
            "GET /orders",
            "shop",
            "box-1",
            0,
            "error",
            span,
            "0000000000000000",
            "server",
            "timeout",
            { "http.response.status_code": "503" },
            { "service.name": "shop" },
            [{ ts, name: "exception", attrs: { "exception.type": "Timeout" } }],
          ],
          [
            String(BigInt(ts) + 1n),
            10000000,
            "read inventory",
            "db",
            "box-1",
            0,
            "ok",
            "3".repeat(16),
            span,
            "client",
            "",
            { "db.system": "postgresql" },
            {},
            [],
          ],
        ]
      : [
          [ts, 350000000, trace, span, "shop", "GET /orders", "error", "503"],
          [
            String(BigInt(ts) - 4000000000n),
            10000000,
            "1".repeat(32),
            "1".repeat(16),
            "shop",
            "GET /orders",
            "ok",
            "200",
          ],
          [
            ts,
            50000000000,
            "2".repeat(32),
            "2".repeat(16),
            "shop",
            "POST /api/agent/v1/poll",
            "ok",
            "200",
          ],
        ];
    const names = trace_id
      ? "ts duration name service host pid status span_id parent_id kind status_message attrs resource events"
      : "ts duration trace_id span_id service name status http_code";
    const columns = names
      .split(" ")
      .map((name, i) => ({ name, type: ["timestamp", "duration"][i] ?? "string" }));
    const window = { from_ns: String(from), to_ns: String(to) };
    const inside = rows.filter(([at]) => BigInt(String(at)) >= from && BigInt(String(at)) <= to);
    const records = [
      { type: "meta", schema_version: 1, columns, window },
      ...inside.map((values) => ({ type: "row", values })),
    ];
    await route.fulfill({ body: records.map((record) => JSON.stringify(record)).join("\n") });
  });
  const url = `${auth.origin}/app/dashboards/service-health?org=${org}&project=${project}&range=${start}-${start + 10000}`;
  await page.goto(url);
  await expect(page.getByText("3 matching requests")).toBeVisible();
  const query = page.getByText("traces, SQL");
  await expect(query).toBeHidden();
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await query.click();
  await expect(page.locator('[data-panel="requests"] code')).toContainText("FROM spans");
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(query).toBeHidden();
  await page.getByRole("main").evaluate((el) => el.scrollTo(0, 0));
  const log = page.getByLabel("Log scale");
  await expect(log).toBeChecked();
  await log.uncheck();
  await expect(page.locator("[data-request]")).toHaveCount(3);
  await page.getByLabel("Endpoint", { exact: true }).selectOption("GET /orders");
  await page.getByLabel("Sort requests").selectOption("Newest");
  const chart = page.getByRole("img", { name: /Request durations/u });
  const box = await chart.boundingBox();
  if (!box) throw new Error("Missing scatter plot");
  await page.mouse.move(box.x + box.width * 0.3, box.y + 1);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width * 0.7, box.y + box.height * 0.6);
  await page.mouse.up();
  await expect(page.locator("[data-request]")).toHaveCount(1);
  const zoomed = page.url();
  const [from = 0, to = 0] =
    new URL(zoomed).searchParams.get("range")?.split("-").map(Number) ?? [];
  expect(Math.abs(from - start - 3000)).toBeLessThan(50);
  expect(Math.abs(to - start - 7000)).toBeLessThan(50);
  const position = { x: box.width / 2, y: box.height / 8 };
  await chart.hover({ position });
  await expect(page.getByRole("tooltip")).toContainText("503");
  await chart.click({ position });
  const row = page.getByRole("treeitem", { name: /read inventory/u });
  await expect(page.getByRole("treeitem", { name: /GET \/orders/u })).toHaveAttribute(
    "aria-selected",
    "true",
  );
  await expect(page.getByRole("region", { name: "exception" })).toContainText("Timeout");
  expect(reads).toEqual([trace]);
  expect(new URL(page.url()).searchParams.get("span")).toBe(span);
  await row.click();
  await expect(page).toHaveURL(/span=3333333333333333/u);
  await page.reload();
  await expect(row).toHaveAttribute("aria-selected", "true");
  await expect(page.getByRole("region", { name: "Selection" })).toContainText("postgresql");
  await expect(page.getByText("HTTP 503").first()).toBeVisible();
  await page.getByRole("link", { name: "Service health" }).click();
  await expect(page).toHaveURL(zoomed);
  await expect(page.getByLabel("Endpoint", { exact: true })).toHaveValue("GET /orders");
  await expect(page.getByLabel("Sort requests")).toHaveValue("Newest");
  await expect(log).not.toBeChecked();
  await expect(page.locator("[data-request]")).toHaveCount(1);
  await page.keyboard.press("z");
  await expect(page.locator("[data-request]")).toHaveCount(2);
  await expect(page).not.toHaveURL(zoomed);
  await page.goBack();
  await expect(page).toHaveURL(zoomed);
  await expect(page.locator("[data-request]")).toHaveCount(1);
  await page.goBack();
  await expect(page).toHaveURL(url);
  await expect(page.locator("[data-request]")).toHaveCount(2);
  await expect(page.getByLabel("Endpoint", { exact: true })).toHaveValue("GET /orders");
  await page.getByRole("button", { name: "Zoom to spike" }).click();
  await expect(page.locator("[data-request]")).toHaveCount(1);
});
