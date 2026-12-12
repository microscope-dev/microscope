import type { RouteDefinition } from "@solidjs/router";
import { createContext, useContext } from "solid-js";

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
  /** Where the top bar, drawer, and Ctrl+K list it. Absent keeps it out of the nav. */
  nav?: "everywhere" | "cloud";
  /** Needs services: true for the whole product, or a pattern for just some of its pages. */
  cloudOnly: boolean | RegExp;
  /** Full paths that are rearrangeable workspaces; everything else is an App Page. */
  workspaces?: readonly RegExp[];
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
  "/app/join",
];

const ID = /^[a-z][a-z-]*$/u;
const BASE = /^\/app(\/[a-z][a-z0-9-]*)*$/u;

const trim = (path: string) => path.replace(/\/+$/u, "") || "/";

const owns = (product: Product, path: string) =>
  path === product.base || (!product.exact && path.startsWith(`${product.base}/`));

/** What a page belongs to: a product, the sign-in pages, or nothing. */
export interface Area {
  id: string;
  label: string;
}

const AUTH: Area = { id: "auth", label: "Sign in" };
const MISSING: Area = { id: "missing", label: "Not found" };

/** What the shell knows about the products, checked once when the app starts. */
export interface Products {
  readonly list: readonly Product[];
  /** What a path shows in a mode. Under `microscope web`, cloud-only pages are missing. */
  area: (path: string, mode: Mode) => Area;
  /** A real page this mode leaves out, such as Machines under `microscope web`. */
  hides: (path: string, mode: Mode) => boolean;
  isWorkspace: (path: string) => boolean;
  /** The products in the nav, in list order. */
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
    if (product.nav === "everywhere" && product.cloudOnly === true) {
      throw new Error(`product ${product.id} is cloud-only, so it cannot be in the local nav`);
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
    const hidden = cloud === true || (cloud instanceof RegExp && cloud.test(at));
    return mode === "local" && hidden ? MISSING : product;
  };

  return {
    list,
    area,
    hides: (path, mode) => area(path, mode).id === MISSING.id && area(path, "cloud") !== MISSING,
    isWorkspace: (path) => {
      const at = trim(path);
      return of(at)?.workspaces?.some((pattern) => pattern.test(at)) ?? false;
    },
    nav: (mode) =>
      list.filter((product) => product.nav === "everywhere" || (product.nav && mode === "cloud")),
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
