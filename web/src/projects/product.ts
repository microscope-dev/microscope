import type { Product } from "../product";

export const projectsProduct: Product = {
  id: "projects",
  label: "Projects",
  base: "/app/projects",
  nav: "cloud",
  cloudOnly: true,
  routes: () => import("./routes"),
};
