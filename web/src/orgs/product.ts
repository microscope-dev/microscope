import type { Product } from "../product";

export const orgsProduct: Product = {
  id: "orgs",
  label: "Organizations",
  base: "/app/orgs",
  cloudOnly: true,
  routes: () => import("./routes"),
};
