import type { Product } from "../product";

export const accountProduct: Product = {
  id: "account",
  label: "Account",
  base: "/app/account",
  cloudOnly: true,
  routes: () => import("./routes"),
};
