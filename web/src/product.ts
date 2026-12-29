import type { RouteDefinition } from "@solidjs/router";
import { createContext, useContext } from "solid-js";

import type { IconName } from "./home/SymbolIcon";
import type { Visit } from "./visits";

/**
 * One product under /app, such as Dashboards or Machines. The shell reads only this: it never
 * names a product, so adding one means writing a module and listing it in products.ts.
 */
export interface Product {
  /** Stable name, such as "dashboards". Pane workspaces and palette ids are built from it. */
  id: string;
  label: string;
  /** The URL prefix the product owns, matched by whole segments. Its nav link goes here. */
  base: string;
  /** Own only `base` itself, not what is under it. Home uses this for /app. */
  exact?: boolean;
  /** Where the sidebar and Ctrl+K list it, and its icon there. Absent keeps it out of both. */
  nav?: { in: "everywhere" | "cloud" | "local"; icon: IconName };
  /** Needs services: true for the whole product, or a pattern for just some of its pages. */
  cloudOnly: boolean | RegExp;
  /** Runs only under `microscope web`, never in the cloud app. */
  localOnly?: boolean;
  /** Full paths that are rearrangeable workspaces; everything else is an App Page. */
  workspaces?: readonly RegExp[];
  /** A full-width workspace can put navigation in its first menu instead of a sidebar. */
  workspaceNavigation?: "sidebar" | "menu";
  /**
   * Its pages, with paths relative to `base`. Pass `() => import("./routes")` so the table and
   * its pages load only when someone opens the product.
   */
  routes: readonly RouteDefinition[] | (() => Promise<{ routes: readonly RouteDefinition[] }>);
  /**
   * Which of its cloud pages Home lists under Recently visited, from the full path and query.
   * Keep it small: it loads with the shell.
   */
  visit?: (path: string, search: string) => Visit | null;
}

export type Mode = "local" | "cloud";

/** The sign-in pages, which belong to the shell rather than a product. */
export const AUTH_PAGES: readonly string[] = [
  "/app/login",
  "/app/signup",
  "/app/confirm-email",
  "/app/login-link",
  "/app/reset-password",
  "/app/signed-in",
  "/app/sso",
  "/app/cli-login",
];

const ID = /^[a-z][a-z-]*$/u;
const BASE = /^\/app(\/[a-z][a-z0-9-]*)*$/u;

const trim = (path: string) => path.replace(/\/+$/u, "") || "/";

const owns = (product: Product, path: string) =>
  path === product.base || (!product.exact && path.startsWith(`${product.base}/`));

/** What a page belongs to: a product, the sign-in pages, or nothing. */
export type Area = Pick<Product, "id" | "label" | "workspaceNavigation">;

const AUTH: Area = { id: "auth", label: "Sign in" };
const MISSING: Area = { id: "missing", label: "Not found" };

/** What the shell knows about the products, checked once when the app starts. */
export interface Products {
  readonly list: readonly Product[];
  /** What a path shows in a mode. Pages that belong to the other mode are missing. */
  area: (path: string, mode: Mode) => Area;
  /** A real page this mode leaves out, such as Machines under `microscope web` or Debugger in cloud. */
  hides: (path: string, mode: Mode) => boolean;
  isWorkspace: (path: string) => boolean;
  /** The products in the nav, in list order. Home's sections come before them in the cloud. */
  nav: (mode: Mode) => readonly Product[];
  /** The visit a cloud page counts as, if any. */
  visit: (path: string, search: string) => Visit | null;
}

/** Checks a product list and answers path questions about it. Throws on a bad list. */
export function createProducts(list: readonly Product[]): Products {
  // The shell tells these areas apart by id, so no product may take theirs.
  const seen = new Set<string>([AUTH.id, MISSING.id]);
  for (const product of list) {
    if (!ID.test(product.id) || seen.has(product.id)) {
      throw new Error(`product id ${product.id} is malformed or taken`);
    }
    seen.add(product.id);
    if (!BASE.test(product.base) || (product.base === "/app" && !product.exact)) {
      throw new Error(`product ${product.id} cannot own ${product.base}`);
    }
    if (product.cloudOnly === true && product.localOnly) {
      throw new Error(`product ${product.id} cannot be both cloud-only and local-only`);
    }
    if (
      (product.nav?.in === "everywhere" || product.nav?.in === "local") &&
      product.cloudOnly === true
    ) {
      throw new Error(`product ${product.id} is cloud-only, so it cannot be in the local nav`);
    }
    if ((product.nav?.in === "everywhere" || product.nav?.in === "cloud") && product.localOnly) {
      throw new Error(`product ${product.id} is local-only, so it cannot be in the cloud nav`);
    }
    const clash = [
      ...AUTH_PAGES,
      ...list.filter((other) => other !== product).map((other) => other.base),
    ].find((path) => owns(product, path) || path === product.base);
    if (clash !== undefined) {
      throw new Error(`product ${product.id} overlaps ${clash}`);
    }
  }

  const of = (path: string) => list.find((product) => owns(product, path));

  const area = (path: string, mode: Mode): Area => {
    const at = trim(path);
    const product = of(at);
    if (product === undefined) {
      // Nobody signs in to `microscope web`.
      return AUTH_PAGES.includes(at) && mode === "cloud" ? AUTH : MISSING;
    }
    const cloud = product.cloudOnly;
    const hidden =
      (mode === "local" && (cloud === true || (cloud instanceof RegExp && cloud.test(at)))) ||
      (mode === "cloud" && product.localOnly === true);
    return hidden ? MISSING : product;
  };

  return {
    list,
    area,
    hides: (path, mode) =>
      area(path, mode).id === MISSING.id &&
      area(path, mode === "local" ? "cloud" : "local").id !== MISSING.id,
    isWorkspace: (path) => {
      const at = trim(path);
      return of(at)?.workspaces?.some((pattern) => pattern.test(at)) ?? false;
    },
    nav: (mode) =>
      list.filter((product) => product.nav?.in === "everywhere" || product.nav?.in === mode),
    visit: (path, search) => {
      const at = trim(path);
      return of(at)?.visit?.(at, search) ?? null;
    },
  };
}

export const ProductsContext = createContext<Products>();

export function useProducts(): Products {
  const products = useContext(ProductsContext);
  if (!products) {
    throw new Error("useProducts outside the app");
  }
  return products;
}
