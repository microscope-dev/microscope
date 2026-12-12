import { afterEach, describe, expect, test, vi } from "vitest";

import { onUnauthorized } from "../src/api";
import {
  browserBudget,
  declaredSize,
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
    expect(captureLink({ url: "https://m.dev/app/dashboards/sessions/3", captureId: 9 })).toBe(
      "https://m.dev/app/dashboards/captures/9",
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

  test("read a Content-Length only when it is a number", () => {
    expect(declaredSize("123")).toBe(123);
    expect(declaredSize(null)).toBeNull();
    expect(declaredSize("")).toBeNull();
    expect(declaredSize("12 MB")).toBeNull();
  });

  // A proxy can strip Content-Length or send an empty one; the download must still stop at
  // the budget rather than read everything into the tab.
  test.each([
    ["no Content-Length", null],
    ["an empty Content-Length", ""],
  ])("cap a download with %s and leave a big capture on services", async (_, header) => {
    const chunk = new Uint8Array(MB);
    let sent = 0;
    let cancelled = false;
    const body = new ReadableStream<Uint8Array>({
      pull: (controller) => {
        sent += 1;
        controller.enqueue(chunk);
      },
      cancel: () => {
        cancelled = true;
      },
    });
    const headers = header === null ? {} : { "content-length": header };
    const summary = { name: "big.usprof", samples: 1 };
    vi.stubGlobal("fetch", (url: string) =>
      Promise.resolve(
        url.endsWith("/download")
          ? new Response(body, { headers })
          : new Response(JSON.stringify(summary), {
              headers: { "content-type": "application/json" },
            }),
      ),
    );
    const opened = await openCloud("13", false);
    expect(opened.where).toBe("server");
    expect(cancelled).toBe(true);
    // The stream may pull a chunk ahead of the reader.
    expect(sent).toBeLessThanOrEqual(66);
    if (opened.where === "server") {
      expect(opened.capture.file.bytes).toBeNull();
      expect(opened.reason).toContain("more than this browser can hold");
    }

    vi.stubGlobal("fetch", () =>
      Promise.resolve(new Response(new Uint8Array([1, 2, 3]), { headers })),
    );
    const fits = await openCloud("14", false);
    expect(fits.where).toBe("browser");
    if (fits.where === "browser") {
      expect((await fits.input.bytes()).byteLength).toBe(3);
    }
  });

  test("say plainly when a capture cannot be read", async () => {
    vi.stubGlobal("fetch", () =>
      Promise.resolve(new Response('{"error":"no such capture"}', { status: 404 })),
    );
    await expect(openCloud("5", false)).rejects.toThrow("you cannot read its project");
    await expect(openCloud("5", true)).rejects.toThrow("you cannot read its project");
    vi.stubGlobal("fetch", () => Promise.resolve(new Response("", { status: 401 })));
    const heard = vi.fn();
    const stop = onUnauthorized(heard);
    await expect(serverSource("5").query("profile", {})).rejects.toThrow("Sign in");
    await expect(openCloud("5", false)).rejects.toThrow("Sign in");
    stop();
    // The app hears each 401, so an expired session sends the person to sign in.
    expect(heard).toHaveBeenCalledTimes(2);
    vi.stubGlobal("fetch", () =>
      Promise.resolve(new Response('{"error":"too big"}', { status: 413 })),
    );
    await expect(serverSource("5").query("profileTree", {})).rejects.toThrow("too big");
  });
});
