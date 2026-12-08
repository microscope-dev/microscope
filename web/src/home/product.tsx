import { lazy } from "solid-js";

import { Redirect } from "../pages/Placeholder";
import type { Product } from "../product";
import { useRuntime } from "../runtime";

const HomePage = lazy(() => import("../pages/Home"), { export: "HomePage" });

function Home() {
  const runtime = useRuntime();
  return runtime.mode === "local" ? <Redirect to="/app/debug/start" /> : <HomePage />;
}

/** The cloud launcher, reached from the top bar's Microscope brand link. */
export const homeProduct: Product = {
  id: "home",
  label: "Home",
  base: "/app",
  exact: true,
  cloudOnly: false,
  routes: [{ path: "/", component: Home }],
};
