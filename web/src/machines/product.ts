import type { Product } from "../product";

export const machinesProduct: Product = {
  id: "machines",
  label: "Machines",
  base: "/app/machines",
  nav: "cloud",
  cloudOnly: true,
  routes: () => import("./routes"),
};
