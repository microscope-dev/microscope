import { readFile } from "node:fs/promises";
import * as path from "node:path";
import { gzipSync } from "node:zlib";

/** The plan's budget for the JavaScript a first visit loads before any lazy chunk. */
const BUDGET = 65 * 1024;

const built = path.join(import.meta.dirname, "..", "build", "web");
const html = await readFile(path.join(built, "index.html"), "utf8");

const initial = [
  ...html.matchAll(/<script[^>]+type="module"[^>]+src="([^"]+)"/gu),
  ...html.matchAll(/<link[^>]+rel="modulepreload"[^>]+href="([^"]+)"/gu),
].map((match) => match[1] ?? "");

if (initial.length === 0) {
  throw new Error("build/web/index.html loads no module scripts; is the build broken?");
}

const sizes = await Promise.all(
  initial.map(async (file) => gzipSync(await readFile(path.join(built, file))).length),
);
let total = 0;
for (const [at, size] of sizes.entries()) {
  total += size;
  process.stdout.write(`${initial[at]}: ${(size / 1024).toFixed(1)} KB gzip\n`);
}
process.stdout.write(`initial JS: ${(total / 1024).toFixed(1)} KB gzip of ${BUDGET / 1024} KB\n`);
if (total > BUDGET) {
  process.stderr.write(
    "error: the initial JS is over budget; lazy-load what the shell does not need\n",
  );
  process.exit(1);
}
