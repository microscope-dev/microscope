import type { Product } from "../product";

export const debuggerProduct: Product = {
  id: "debugger",
  label: "Debugger",
  base: "/app/debug",
  nav: "local",
  cloudOnly: false,
  localOnly: true,
  workspaces: [/^\/app\/debug\/s\/[^/]+$/u],
  routes: () => import("./routes"),
};
