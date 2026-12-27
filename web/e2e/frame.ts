import { readFile } from "node:fs/promises";
import type { ServerResponse } from "node:http";
import * as path from "node:path";

/** Match the opaque-origin renderer served by the CLI, not an unsandboxed static page. */
export async function serveFrame(response: ServerResponse, built: string) {
  const body = await readFile(path.join(built, "visualizer-frame.bin"));
  response.writeHead(200, {
    "Content-Type": "text/html; charset=utf-8",
    "Cache-Control": "no-store",
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
    "Content-Security-Policy":
      "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'wasm-unsafe-eval'; worker-src blob:; frame-ancestors 'self'; base-uri 'none'; form-action 'none'",
  });
  response.end(body);
}
