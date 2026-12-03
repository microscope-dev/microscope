import type { Product } from "../product";

export const debuggerProduct: Product = {
  id: "debugger",
  label: "Debugger",
  base: "/app/debug",
  nav: "everywhere",
  cloudOnly: false,
  workspaces: [/^\/app\/debug\/s\/[^/]+$/u],
  routes: () => import("./routes"),
};
