import type { Product } from "../product";

export const debuggerProduct: Product = {
  id: "debugger",
  label: "Debugger",
  base: "/app/debug",
  nav: { in: "local", icon: "Debugger" },
  cloudOnly: false,
  localOnly: true,
  workspaces: [/^\/app\/debug\/s\/[^/]+$/u],
  workspaceNavigation: "menu",
  routes: () => import("./routes"),
};
