import type { Product } from "../product";
import { idIn } from "../visits";

export const machinesProduct: Product = {
  id: "machines",
  label: "Machines",
  base: "/app/machines",
  nav: "cloud",
  cloudOnly: true,
  routes: () => import("./routes"),
  visit: (path) => {
    const id = idIn(/^\/app\/machines\/([^/]+)$/u.exec(path)?.[1]);
    return id === null ? null : { kind: "machine", id };
  },
};
