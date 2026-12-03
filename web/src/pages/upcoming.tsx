import type { Product } from "../product";
import { Placeholder } from "./Placeholder";

/** Products still to come. Each real one replaces its entry here with its own module. */
const upcoming = (id: string, label: string): Product => ({
  id,
  label,
  base: `/app/${id}`,
  cloudOnly: true,
  routes: [{ path: "/*rest", component: () => <Placeholder title={label} epic={11} /> }],
});

export const metricsProduct = upcoming("metrics", "Metrics");
export const logsProduct = upcoming("logs", "Logs");
export const tracesProduct = upcoming("traces", "Traces");
