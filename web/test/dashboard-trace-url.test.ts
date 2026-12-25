import { describe, expect, test } from "vitest";

import { linkedTrace, urlWithTrace } from "../src/dashboards/focus";

const TRACE = "0123456789abcdef0123456789abcdef";

describe("trace ID in dashboard URL", () => {
  test("sets and clears valid 32-hex trace IDs while preserving other params and hash", () => {
    const withTrace = urlWithTrace(
      "/app/dashboards/local",
      "?starter=service-health",
      "#top",
      TRACE.toUpperCase(),
    );
    expect(withTrace).toBe(`/app/dashboards/local?starter=service-health&trace=${TRACE}#top`);
    expect(linkedTrace(new URL(`http://localhost${withTrace}`).search)).toBe(TRACE);

    const cleared = urlWithTrace(
      "/app/dashboards/local",
      `?starter=service-health&trace=${TRACE}`,
      "#top",
      "",
    );
    expect(cleared).toBe("/app/dashboards/local?starter=service-health#top");
    expect(linkedTrace(new URL(`http://localhost${cleared}`).search)).toBeUndefined();
  });

  test("ignores invalid or all-zero trace IDs", () => {
    expect(urlWithTrace("/app/dashboards/local", "", "", "not-a-trace")).toBe(
      "/app/dashboards/local",
    );
    expect(urlWithTrace("/app/dashboards/local", "", "", "0".repeat(32))).toBe(
      "/app/dashboards/local",
    );
  });
});
