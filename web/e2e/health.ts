/**
 * Checks for long sessions and failure modes: errors nobody handled, and how much memory and
 * how many Workers a page holds.
 *
 * What each browser can measure:
 * - Chromium: the page's JS heap after a forced GC (CDP), Worker count, and wasm memory.
 * - Firefox: Worker count and wasm memory only. It has no heap API and no way to force a GC.
 * Neither can see a Worker's own JS heap; the wasm size the engine reports covers most of it.
 */
import { type CDPSession, type Page, test } from "@playwright/test";

import { expect } from "./support";

/**
 * Collects uncaught errors and unhandled rejections from the page. Install it before the page
 * loads. Rejections are caught in the page as well, since a browser may not report them.
 */
export async function watchErrors(page: Page): Promise<() => string[]> {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(`pageerror: ${error.message}`));
  await page.exposeFunction("e2eReportRejection", (text: string) => {
    errors.push(`unhandled rejection: ${text}`);
  });
  await page.addInitScript(() => {
    window.addEventListener("unhandledrejection", (event) => {
      const reason: unknown = event.reason;
      void (
        window as unknown as { e2eReportRejection(text: string): Promise<void> }
      ).e2eReportRejection(reason instanceof Error ? reason.message : String(reason));
    });
  });
  return () => [...errors];
}

/**
 * Keeps the last wasm memory size each Worker reported, for leak checks. The capture engine
 * Worker puts it on every answer. Test-only: production code pays nothing for it.
 */
export async function watchWasm(page: Page): Promise<void> {
  await page.addInitScript(() => {
    const Real = window.Worker;
    const sizes = new Map<Worker, number>();
    class Watched extends Real {
      constructor(url: string | URL, options?: WorkerOptions) {
        super(url, options);
        this.addEventListener("message", (event: MessageEvent<{ memory?: unknown }>) => {
          const memory = event.data?.memory;
          if (typeof memory === "number") {
            sizes.set(this, memory);
          }
        });
      }

      override terminate() {
        sizes.delete(this);
        super.terminate();
      }
    }
    window.Worker = Watched;
    Object.assign(window, { e2eWasmBytes: () => [...sizes.values()].reduce((a, b) => a + b, 0) });
  });
}

export const wasmBytes = (page: Page) =>
  page.evaluate(() => (window as unknown as { e2eWasmBytes(): number }).e2eWasmBytes());

/** Live dedicated Workers, as the browser reports them. */
export async function workerCount(page: Page): Promise<number> {
  // A terminated Worker's close event can trail by a task; let it land.
  await page.evaluate(
    () =>
      new Promise((done) => {
        setTimeout(done, 0);
      }),
  );
  return page.workers().length;
}

/** The page's JS heap after a full GC, in bytes. Chromium only; null elsewhere. */
export async function heapAfterGc(cdp: CDPSession | null): Promise<number | null> {
  if (cdp === null) {
    return null;
  }
  // Twice: the first pass can free objects whose finalizers free more.
  await cdp.send("HeapProfiler.collectGarbage");
  await cdp.send("HeapProfiler.collectGarbage");
  const { usedSize } = await cdp.send("Runtime.getHeapUsage");
  return usedSize;
}

export interface Usage {
  heap: number | null;
  workers: number;
  wasm: number;
}

/** A CDP session in Chromium, for the heap; null in other browsers. */
export function cdpFor(page: Page): Promise<CDPSession | null> {
  return page.context().browser()?.browserType().name() === "chromium"
    ? page.context().newCDPSession(page)
    : Promise.resolve(null);
}

export async function usage(page: Page, cdp: CDPSession | null): Promise<Usage> {
  return {
    heap: await heapAfterGc(cdp),
    workers: await workerCount(page),
    wasm: await wasmBytes(page),
  };
}

const MB = 1024 * 1024;

/**
 * Fails when a soak grew the heap by more than `heapMb`, or changed the Worker count or the
 * wasm memory at all, and notes the numbers on the test either way.
 */
export function expectFlat(name: string, before: Usage, after: Usage, heapMb: number): void {
  const grew = before.heap === null || after.heap === null ? null : after.heap - before.heap;
  expect.soft(after.workers, `${name}: live Workers`).toBe(before.workers);
  expect.soft(after.wasm, `${name}: wasm memory`).toBe(before.wasm);
  if (grew !== null) {
    expect.soft(grew / MB, `${name}: heap growth in MB`).toBeLessThan(heapMb);
  }
  const heap = grew === null ? "heap n/a" : `heap ${(grew / MB).toFixed(2)} MB`;
  test.info().annotations.push({
    type: "soak",
    description: `${name}: ${heap}, workers ${before.workers}→${after.workers}, wasm ${before.wasm}→${after.wasm}`,
  });
}
