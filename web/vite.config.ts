import solid from "@solidjs/vite-plugin";
import { playwright } from "@vitest/browser-playwright";
import type { ProxyOptions } from "vite";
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
  // A WebSocket upgrade emits proxyReqWs instead, and needs the session cookie just the same.
  proxy.on("proxyReqWs", rename);
  proxy.on("proxyRes", (response) => {
    response.headers["set-cookie"] = response.headers["set-cookie"]?.map(fromServices);
  });
};

export default defineConfig({
  plugins: [solid()],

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
    proxy: {
      // ws: remote debug sessions relay through an /api socket.
      "/api": { target: services, changeOrigin: true, ws: true, configure: devCookie },
      "/buildid": { target: services, changeOrigin: true, configure: devCookie },
    },
  },
  test: {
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
          setupFiles: ["test/props.ts"],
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
            provider: playwright(),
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
            provider: playwright(),
            instances: [{ browser: "chromium" }],
            screenshotFailures: false,
          },
        },
      },
    ],
  },
});
