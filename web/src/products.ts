import { accountProduct } from "./account/product";
import { adminProduct } from "./admin/product";
import { debuggerProduct } from "./debugger/product";
import { homeProduct } from "./home/product";
import { machinesProduct } from "./machines/product";
import { orgsProduct } from "./orgs/product";
import { logsProduct, metricsProduct, tracesProduct } from "./pages/upcoming";
import type { Product } from "./product";
import { profilerProduct } from "./profiler/product";
import { projectsProduct } from "./projects/product";

/** Every product the app ships, in nav order. Add a product by adding its module here. */
export const PRODUCTS: readonly Product[] = [
  homeProduct,
  projectsProduct,
  debuggerProduct,
  profilerProduct,
  machinesProduct,
  orgsProduct,
  accountProduct,
  adminProduct,
  metricsProduct,
  logsProduct,
  tracesProduct,
];
