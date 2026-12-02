import { afterEach, describe, expect, it, vi } from "vitest";

import { LiveDrawing } from "../src/debugger/panes/LiveDrawing";
import type { LiveListener, Sandbox } from "../src/visualize/sandbox";
import { cleanup, render } from "./render";

afterEach(cleanup);

describe("a live drawing", () => {
  it("refuses and frees a frame larger than it shows, whoever sent it", async () => {
    const huge = await createImageBitmap(new ImageData(5_000, 1));
    // Stands in for a sandbox whose worker let the frame through.
    const sandbox = {
      live: (
        ...[, , , , , listener]: [unknown, unknown, unknown, unknown, unknown, LiveListener]
      ) => {
        listener.started();
        return {
          frame: () => listener.frame(huge),
          update: () => {},
          resize: () => {},
          pointer: () => {},
          key: () => {},
          stop: () => {},
        };
      },
    } as unknown as Sandbox;
    const shown = render(() => (
      <LiveDrawing
        card="card"
        job={{
          stop: 1,
          source: { name: "huge", digest: "huge", source: "" },
          inputs: {},
          paths: {},
          previous: null,
        }}
        active
        sandbox={() => sandbox}
        onSelect={() => {}}
      />
    ));
    await vi.waitFor(() => {
      expect(shown.querySelector('[role="alert"]')?.textContent).toContain(
        "the canvas is 5000 × 1; a live drawing is at most 4096 pixels a side",
      );
    });
    expect(huge.width).toBe(0);
    expect(shown.querySelector("canvas")?.width).not.toBe(5_000);
  });
});
