import type { Product } from "../product";

export const adminProduct: Product = {
  id: "admin",
  label: "Admin",
  base: "/app/admin",
  cloudOnly: true,
  routes: () => import("./routes"),
};
