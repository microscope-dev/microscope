import { createReadStream, readFileSync, statSync } from "node:fs";
import path from "node:path";
import { pipeline } from "node:stream";
import { createGzip } from "node:zlib";

import solid from "@solidjs/vite-plugin";
import { playwright } from "@vitest/browser-playwright";
import type { Connect, Plugin, ProxyOptions } from "vite";
import { defineConfig } from "vitest/config";

import { fromServices, toServices } from "./dev-cookies.ts";

const services = process.env.MICROSCOPE_SERVICES_URL ?? "http://127.0.0.1:8080";

/** Services' cookies are __Host-, which a plain-http dev origin cannot store; the page keeps dev-. */
function rename(request: {
  getHeader: (name: string) => unknown;
  setHeader: (name: string, value: string) => unknown;
}) {
  const cookie = request.getHeader("cookie");
  if (typeof cookie === "string") {
    request.setHeader("cookie", toServices(cookie));
  }
}

const devCookie: NonNullable<ProxyOptions["configure"]> = (proxy) => {
  proxy.on("proxyReq", rename);
  proxy.on("proxyRes", (response) => {
    response.headers["set-cookie"] = response.headers["set-cookie"]?.map(fromServices);
  });
};

/**
 * A running `microscope debug --web`, such as http://127.0.0.1:7341, to develop against instead of
 * services. Open the link it printed first: the cookie that sets is good for every port. It only
 * answers its own pages, so requests must name it as their origin.
 */
const session = process.env.MICROSCOPE_SESSION_URL;

const apiProxy: Record<string, ProxyOptions> = {
  "/api": session
    ? { target: session, changeOrigin: true, ws: true, headers: { origin: session } }
    : { target: services, changeOrigin: true, configure: devCookie },
  "/buildid": { target: services, changeOrigin: true, configure: devCookie },
};

const MIME_BY_EXT: Record<string, string> = {
  ".css": "text/css; charset=utf-8",
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".map": "application/json; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".svg": "image/svg+xml",
  ".txt": "text/plain; charset=utf-8",
  ".wasm": "application/wasm",
};

// The standalone CLI embeds the same two scripts in web/frame.rs. Never serve this
// document as ordinary application HTML: its worker needs a separate CSP.
function frameSource() {
  const dir = path.join(import.meta.dirname, "src/visualize");
  const read = (name: string) => readFileSync(path.join(dir, name), "utf8");
  const section = read("section.js").replaceAll(/^export /gmu, "");
  const worker = JSON.stringify(`${section}\n${read("worker.js")}`).replaceAll("<", "\\u003c");
  return `<!doctype html><meta charset="utf-8"><title>microscope renderers</title><script>const WORKER_SOURCE = ${worker};\n${read("frame.js")}</script>`;
}

const serveFrame =
  (page: () => string): Connect.NextHandleFunction =>
  (req, res, next) => {
    if (req.url?.split("?")[0] !== "/visualizer-frame") {
      next();
      return;
    }
    res.setHeader("Content-Type", "text/html; charset=utf-8");
    res.setHeader("Cache-Control", "no-store");
    res.setHeader("X-Content-Type-Options", "nosniff");
    res.setHeader("Referrer-Policy", "no-referrer");
    res.setHeader(
      "Content-Security-Policy",
      "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'wasm-unsafe-eval'; worker-src blob:; frame-ancestors 'self'; base-uri 'none'; form-action 'none'",
    );
    res.end(page());
  };

function visualizerFrame(): Plugin {
  const fileName = "visualizer-frame.bin";
  return {
    name: "microscope-visualizer-frame",
    configureServer(server) {
      server.middlewares.use(serveFrame(frameSource));
    },
    generateBundle() {
      this.emitFile({ type: "asset", fileName, source: frameSource() });
    },
    configurePreviewServer(server) {
      const file = path.resolve(server.config.root, server.config.build.outDir, fileName);
      server.middlewares.use(serveFrame(() => readFileSync(file, "utf8")));
    },
  };
}

/** Adds immutable caching for hashed assets and gzip compression to static files in `vite preview`. */
function previewTransport(): Plugin {
  let outDir = path.resolve(import.meta.dirname, "../build/web");
  return {
    name: "microscope-preview-transport",
    configResolved(config) {
      outDir = path.resolve(config.root, config.build.outDir);
    },
    configurePreviewServer(server) {
      server.middlewares.use((req, res, next) => {
        const rawUrl = req.url ?? "/";
        const urlPath = rawUrl.split("?")[0] ?? "/";
        if (urlPath.startsWith("/api/") || urlPath.startsWith("/buildid/")) {
          next();
          return;
        }
        if (urlPath.startsWith("/assets/")) {
          res.setHeader("Cache-Control", "public, max-age=31536000, immutable");
        }
        const accept = req.headers["accept-encoding"];
        if (req.method !== "GET" || typeof accept !== "string" || !accept.includes("gzip")) {
          next();
          return;
        }
        const rel = urlPath === "/" ? "index.html" : urlPath.replace(/^\/+/u, "");
        let filePath = path.resolve(outDir, rel);
        if (!filePath.startsWith(`${outDir}${path.sep}`)) {
          next();
          return;
        }
        let isFile = false;
        try {
          isFile = statSync(filePath).isFile();
        } catch {
          isFile = false;
        }
        if (!isFile && !path.extname(rel)) {
          filePath = path.join(outDir, "index.html");
          try {
            isFile = statSync(filePath).isFile();
          } catch {
            isFile = false;
          }
        }
        if (!isFile) {
          next();
          return;
        }
        const mime = MIME_BY_EXT[path.extname(filePath).toLowerCase()];
        if (!mime) {
          next();
          return;
        }
        res.statusCode = 200;
        res.setHeader("Content-Type", mime);
        res.setHeader("Content-Encoding", "gzip");
        res.setHeader("Vary", "Accept-Encoding");
        pipeline(createReadStream(filePath), createGzip(), res, () => {
          // Client disconnect or stream error closes response cleanly.
        });
      });
    },
  };
}

// Linux needs full Chromium (`channel: "chromium"`) so wild Wasm reads trap instead of crashing
// `headless_shell`; headless macOS without a display crashes full Chromium in AppKit/CVDisplayLink.
const browserProvider =
  process.platform === "darwin"
    ? playwright()
    : playwright({ launchOptions: { channel: "chromium" } });

export default defineConfig({
  plugins: [solid(), visualizerFrame(), previewTransport()],

  // Assets load from /assets/ on every /app route, and fragment links stay on the page.
  base: "/",
  build: {
    outDir: "../build/web",
    emptyOutDir: true,
    sourcemap: true,

    assetsInlineLimit: 0,
  },
  server: {
    host: "127.0.0.1",
    port: 3000,
    strictPort: true,

    allowedHosts: true,
    proxy: apiProxy,
  },
  preview: {
    host: "127.0.0.1",
    port: 3000,
    strictPort: true,

    allowedHosts: true,
    proxy: apiProxy,
  },
  test: {
    fsModuleCache: true,
    provide: { proptestCases: process.env.PROPTEST_CASES ?? "" },
    // `just web-props` multiplies fast-check runs by ~100x; scale the per-test budget to match.
    testTimeout: Number(process.env.PROPTEST_CASES) > 0 ? 30_000 : 5_000,
    expect: { poll: { interval: 2 } },
    projects: [
      {
        extends: true,
        test: {
          name: "unit",
          include: ["test/**/*.test.ts"],
          setupFiles: ["test/props.ts", "test/visual-host-node.ts"],
          environment: "node",
        },
      },
      {
        extends: true,
        optimizeDeps: { include: ["fast-check", "axe-core"] },
        test: {
          name: "browser",
          include: ["test/**/*.test.tsx"],
          setupFiles: ["test/props.ts", "test/browser-setup.ts"],
          browser: {
            enabled: true,
            headless: true,
            provider: browserProvider,
            instances: [{ browser: "chromium" }],
            screenshotFailures: false,
          },
        },
      },
      {
        extends: true,
        server: { fs: { allow: [".."] } },
        define: {
          // `just wasm-bench-capture` writes it; `just web-test` runs that first.
          "import.meta.env.WASM_BENCH_CAPTURE": JSON.stringify(
            `${import.meta.dirname}/../target/wasm-bench/shop-10mb.usprof`,
          ),
        },
        test: {
          name: "bench",
          include: ["test/bench/*.bench.tsx"],
          browser: {
            enabled: true,
            headless: true,
            provider: browserProvider,
            instances: [{ browser: "chromium" }],
            screenshotFailures: false,
          },
        },
      },
    ],
  },
});
