import { accountProduct } from "./account/product";
import { adminProduct } from "./admin/product";
import { visualizersProduct } from "./dashboards/gallery/product";
import { dashboardsProduct } from "./dashboards/product";
import { debuggerProduct } from "./debugger/product";
import { homeProduct } from "./home/product";
import { machinesProduct } from "./machines/product";
import { orgsProduct } from "./orgs/product";
import type { Product } from "./product";
import { projectsProduct } from "./projects/product";

/** Every product the app ships, in nav order. Add a product by adding its module here. */
export const PRODUCTS: readonly Product[] = [
  homeProduct,
  projectsProduct,
  debuggerProduct,
  dashboardsProduct,
  visualizersProduct,
  machinesProduct,
  orgsProduct,
  accountProduct,
  adminProduct,
];
