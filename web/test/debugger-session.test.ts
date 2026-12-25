import { describe, expect, test } from "vitest";

import { defaultFrameIndex, type Frame, leadingSubtleCount } from "../src/debugger/sessionTypes";

const makeFrame = (id: number, name: string, subtle: boolean): Frame => ({
  id,
  name,
  line: subtle ? 0 : 41,
  column: 1,
  source: subtle ? null : { name: "server.cjs", path: "/app/server.cjs" },
  pc: null,
  subtle,
});

describe("frame selection helpers", () => {
  test("picks the first non-subtle frame and falls back to 0 when all are subtle", () => {
    const jsStack = [
      makeFrame(1, "__libc_read", true),
      makeFrame(2, "v8::internal::Runtime_DebugBreak", true),
      makeFrame(3, "handleOrder", false),
      makeFrame(4, "onRequest", false),
    ];
    expect(defaultFrameIndex(jsStack)).toBe(2);
    expect(leadingSubtleCount(jsStack)).toBe(2);

    const nativeStack = [makeFrame(1, "main", false), makeFrame(2, "__libc_start_main", true)];
    expect(defaultFrameIndex(nativeStack)).toBe(0);
    expect(leadingSubtleCount(nativeStack)).toBe(0);

    const allSubtle = [makeFrame(1, "syscall", true), makeFrame(2, "uv__io_poll", true)];
    expect(defaultFrameIndex(allSubtle)).toBe(0);
    expect(leadingSubtleCount(allSubtle)).toBe(0);

    expect(defaultFrameIndex([])).toBe(0);
    expect(leadingSubtleCount([])).toBe(0);
  });
});
