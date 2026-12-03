import type { Product } from "../product";

export const profilerProduct: Product = {
  id: "profiler",
  label: "Profiler",
  base: "/app/profiler",
  nav: "everywhere",
  // Fleet profiling needs services; the hub and /app/profiler/local work offline.
  cloudOnly: /^\/app\/profiler\/(dashboards|sessions|captures|live)(\/|$)/u,
  workspaces: [
    /^\/app\/profiler\/(dashboards|sessions|captures)\/[^/]+$/u,
    /^\/app\/profiler\/(local|live)$/u,
  ],
  routes: () => import("./routes"),
};
