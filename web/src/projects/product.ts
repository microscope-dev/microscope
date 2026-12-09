import type { Product } from "../product";
import { idIn } from "../visits";

export const projectsProduct: Product = {
  id: "projects",
  label: "Projects",
  base: "/app/projects",
  nav: "cloud",
  cloudOnly: true,
  routes: () => import("./routes"),
  // Any of a project's pages counts as visiting the project.
  visit: (path) => {
    const id = idIn(/^\/app\/projects\/([^/]+)(\/[^/]+)?$/u.exec(path)?.[1]);
    return id === null ? null : { kind: "project", id };
  },
};
