import { sections } from "../../home/sections";
import type { Product } from "../../product";

export const visualizersProduct: Product = {
  id: "visualizers",
  label: "Visualizers",
  base: sections.Visualizers,
  nav: { in: "local", icon: "Visualizers" },
  cloudOnly: false,
  routes: () => import("./routes"),
};
