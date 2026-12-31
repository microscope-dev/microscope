import type { Product } from "../product";

export const benchProduct: Product = {
  id: "bench",
  label: "Bench",
  base: "/app/bench",
  cloudOnly: false,
  localOnly: true,
  routes: () => import("./routes"),
};
