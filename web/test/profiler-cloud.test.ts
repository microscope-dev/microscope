import { afterEach, describe, expect, test, vi } from "vitest";

import {
  browserBudget,
  decodeFramed,
  dispositionName,
  openCloud,
  serverSource,
} from "../src/profiler/cloud";
import { captureLink } from "../src/profiler/Upload";

const MB = 1024 * 1024;

function framed(value: unknown, binary: number[]): Uint8Array {
  const json = new TextEncoder().encode(JSON.stringify(value));
  const bytes = new Uint8Array(4 + json.length + binary.length);
  new DataView(bytes.buffer).setUint32(0, json.length, true);
  bytes.set(json, 4);
  bytes.set(binary, 4 + json.length);
  return bytes;
}

describe("cloud captures", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  test("fit smaller devices into a smaller budget", () => {
    expect(browserBudget()).toBe(64 * MB);
    expect(browserBudget(8)).toBe(64 * MB);
    expect(browserBudget(4)).toBe(16 * MB);
  });

  test("decode services' framed answers and refuse cut-short ones", () => {
    const answer = decodeFramed(framed({ nodes: 2 }, [1, 2, 3]));
    expect(answer.value).toEqual({ nodes: 2 });
    expect([...answer.binary]).toEqual([1, 2, 3]);
    const whole = framed({ nodes: 2 }, []);
    expect(() => decodeFramed(whole.subarray(0, whole.length - 1))).toThrow("cut-short");
    expect(() => decodeFramed(new Uint8Array(2))).toThrow("cut-short");
  });

  test("name a download by its Content-Disposition", () => {
    expect(dispositionName('attachment; filename="shop.usprof"', "x")).toBe("shop.usprof");
    expect(dispositionName(null, "capture 7")).toBe("capture 7");
  });

  test("link an upload to its capture page", () => {
    expect(captureLink({ url: "https://m.dev/app/profiler/sessions/3", captureId: 9 })).toBe(
      "https://m.dev/app/profiler/captures/9",
    );
  });

  test("leave a capture over the budget on services without reading it", async () => {
    const summary = { name: "big.usprof", samples: 1 };
    let cancelled = false;
    const body = new ReadableStream({
      cancel: () => {
        cancelled = true;
      },
    });
    const fetch = vi.fn((url: string, init?: RequestInit) => {
      if (url.endsWith("/download")) {
        init?.signal?.addEventListener("abort", () => {
          cancelled = true;
        });
        return Promise.resolve(
          new Response(body, { headers: { "content-length": String(65 * MB) } }),
        );
      }
      return Promise.resolve(
        new Response(JSON.stringify(summary), { headers: { "content-type": "application/json" } }),
      );
    });
    vi.stubGlobal("fetch", fetch);
    const opened = await openCloud("12", false);
    expect(opened.where).toBe("server");
    expect(cancelled).toBe(true);
    if (opened.where === "server") {
      expect(opened.capture.name).toBe("big.usprof");
      expect(opened.capture.file.bytes).toBe(65 * MB);
      expect(opened.reason).toContain("65 MB");
    }
    expect(fetch.mock.calls[1]?.[0]).toBe("/api/captures/12/query");
  });

  test("open a capture within the budget in the browser, downloading again to reopen", async () => {
    const fetch = vi.fn(() =>
      Promise.resolve(
        new Response(new Uint8Array([1, 2]), {
          headers: {
            "content-length": "2",
            "content-disposition": 'attachment; filename="shop.usprof"',
          },
        }),
      ),
    );
    vi.stubGlobal("fetch", fetch);
    const opened = await openCloud("5", false);
    expect(opened.where).toBe("browser");
    if (opened.where === "browser") {
      expect(opened.input.name).toBe("shop.usprof");
      expect((await opened.input.bytes()).byteLength).toBe(2);
      expect(fetch).toHaveBeenCalledTimes(1);
      await opened.input.bytes();
      expect(fetch).toHaveBeenCalledTimes(2);
    }
  });

  test("say plainly when a capture cannot be read", async () => {
    vi.stubGlobal("fetch", () =>
      Promise.resolve(new Response('{"error":"no such capture"}', { status: 404 })),
    );
    await expect(openCloud("5", false)).rejects.toThrow("you cannot read its project");
    await expect(openCloud("5", true)).rejects.toThrow("you cannot read its project");
    vi.stubGlobal("fetch", () => Promise.resolve(new Response("", { status: 401 })));
    await expect(serverSource("5").query("profile", {})).rejects.toThrow("Sign in");
    vi.stubGlobal("fetch", () =>
      Promise.resolve(new Response('{"error":"too big"}', { status: 413 })),
    );
    await expect(serverSource("5").query("profileTree", {})).rejects.toThrow("too big");
  });
});
