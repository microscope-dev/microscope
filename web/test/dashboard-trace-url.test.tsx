import { afterEach, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { Board } from "../src/dashboards/Board";
import type { Dashboard } from "../src/dashboards/model";
import { render } from "./render";

const TRACE_A = "0123456789abcdef0123456789abcdef";
const TRACE_B = "fedcba9876543210fedcba9876543210";

const originalUrl = window.location.pathname + window.location.search + window.location.hash;

afterEach(() => {
  vi.restoreAllMocks();
  history.replaceState(null, "", originalUrl);
});

const dashboard: Dashboard = {
  version: 1,
  title: "Service health",
  panels: [
    {
      id: "spans",
      title: "Request waterfall",
      width: 12,
      sql: "SELECT ts, duration, name, service, status, trace_id, span_id, parent_id FROM spans ORDER BY ts DESC LIMIT 50",
      view: "waterfall",
    },
  ],
};

function mockRunSpans() {
  const bodies: string[] = [];
  vi.spyOn(globalThis, "fetch").mockImplementation((_url, init) => {
    const body = String(init?.body ?? "");
    bodies.push(body);
    const parsed = JSON.parse(body) as { trace_id?: string };
    const allRows = [
      ["1700000000000000000", "50000000", "GET /a", "api", "ok", TRACE_A, "a1", "0000000000000000"],
      ["1700000001000000000", "80000000", "GET /b", "api", "ok", TRACE_B, "b1", "0000000000000000"],
    ];
    const rows = parsed.trace_id ? allRows.filter((row) => row[5] === parsed.trace_id) : allRows;
    return Promise.resolve(
      Response.json({
        columns: [
          { name: "ts", type: "timestamp" },
          { name: "duration", type: "duration" },
          { name: "name", type: "string" },
          { name: "service", type: "string" },
          { name: "status", type: "string" },
          { name: "trace_id", type: "string" },
          { name: "span_id", type: "string" },
          { name: "parent_id", type: "string" },
        ],
        rows,
        truncated: false,
      }),
    );
  });
  return bodies;
}

test("picking a trace in the waterfall updates the URL and initialFocus opens directly on that trace", async () => {
  const bodies = mockRunSpans();
  const container = render(() => (
    <Board
      source={{ kind: "run", name: "Recorded run 1", scope: { org: 0 }, inputs: [] }}
      dashboard={dashboard}
      change={() => {}}
      every={null}
      zoom={() => {}}
      zoomOut={() => {}}
    />
  ));

  const picker = page.getByLabelText("Waterfall trace");
  await expect.element(picker).toBeVisible();
  await userEvent.selectOptions(picker, TRACE_B);
  expect(new URLSearchParams(window.location.search).get("trace")).toBe(TRACE_B);

  // Reopening with initialFocus (as LocalPage does from ?trace=...) queries that trace directly.
  container.remove();
  bodies.length = 0;
  const clear = vi.fn();
  render(() => (
    <Board
      source={{ kind: "run", name: "Recorded run 1", scope: { org: 0 }, inputs: [] }}
      dashboard={dashboard}
      change={() => {}}
      every={null}
      zoom={() => {}}
      zoomOut={() => {}}
      initialFocus={{ trace: TRACE_B }}
      clearFocus={clear}
    />
  ));

  await expect.element(page.getByText(`Trace ${TRACE_B}`)).toBeVisible();
  await expect
    .poll(() => bodies.some((each) => each.includes(`"trace_id":"${TRACE_B}"`)))
    .toBe(true);
  await userEvent.click(page.getByRole("button", { name: "Clear trace" }));
  expect(clear).toHaveBeenCalledOnce();
});
