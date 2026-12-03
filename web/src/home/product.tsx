import { lazy } from "solid-js";

import { Redirect } from "../pages/Placeholder";
import type { Product } from "../product";
import { useRuntime } from "../runtime";

const HomePage = lazy(() => import("../pages/Home"), { export: "HomePage" });

function Home() {
  const runtime = useRuntime();
  return runtime.mode === "local" ? <Redirect to="/app/debug/start" /> : <HomePage />;
}

/** The cloud launcher. Offline, /app only sends you to the Debugger, so the nav leaves it out. */
export const homeProduct: Product = {
  id: "home",
  label: "Home",
  base: "/app",
  exact: true,
  nav: "cloud",
  cloudOnly: false,
  routes: [{ path: "/", component: Home }],
};
