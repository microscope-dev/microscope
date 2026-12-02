import solid from "@solidjs/vite-plugin";
import { playwright } from "@vitest/browser-playwright";
import type { ProxyOptions } from "vite";
import { defineConfig } from "vitest/config";

import { fromServices, toServices } from "./dev-cookies.ts";

const services = process.env.MICROSCOPE_SERVICES_URL ?? "http://127.0.0.1:8080";

const devCookie: NonNullable<ProxyOptions["configure"]> = (proxy) => {
  proxy.on("proxyReq", (request) => {
    const cookie = request.getHeader("cookie");
    if (typeof cookie === "string") {
      request.setHeader("cookie", toServices(cookie));
    }
  });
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
      "/api": { target: services, changeOrigin: true, configure: devCookie },
      "/buildid": { target: services, changeOrigin: true, configure: devCookie },
    },
  },
  test: {
    provide: { proptestCases: process.env.PROPTEST_CASES ?? "" },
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
      // `just wasm-bench` only: it needs the 10 MB capture it writes under target/.
      ...(process.env.WASM_BENCH_CAPTURE
        ? [
            {
              extends: true,
              server: { fs: { allow: [".."] } },
              define: {
                "import.meta.env.WASM_BENCH_CAPTURE": JSON.stringify(
                  process.env.WASM_BENCH_CAPTURE,
                ),
              },
              test: {
                name: "bench",
                include: ["test/bench/*.bench.tsx"],
                browser: {
                  enabled: true,
                  headless: true,
                  provider: playwright(),
                  instances: [{ browser: "chromium" as const }],
                  screenshotFailures: false,
                },
              },
            },
          ]
        : []),
    ],
  },
});
