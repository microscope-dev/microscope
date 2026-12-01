import solid from "@solidjs/vite-plugin";
import type { ProxyOptions } from "vite";
import { defineConfig } from "vite";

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

  base: "./",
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
});
