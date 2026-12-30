import { memoryHistory, type MemoryHistoryAdapter } from "@solidjs/router";
import { flush } from "solid-js";
import { expect, vi } from "vitest";

import { App } from "../src/App";
import type { Product } from "../src/product";
import { render } from "./render";

export const DEFAULT_FEATURES = {
  email: true,
  totp: true,
  passkeys: true,
  agents: true,
  sso: { google: false, github: false, saml: false },
};

export interface MockCloudOptions {
  mode?: "cloud" | "local";
  features?: Record<string, unknown>;
  /** Who `/api/users/me` says is signed in. A promise holds the answer back. */
  me?: Record<string, unknown> | null | Promise<Record<string, unknown> | null>;
  /** Static GET JSON responses keyed by pathname. */
  answers?: Record<string, unknown>;
  /** Custom per-request handler; return `null` to fall back to defaults. */
  handle?: (
    pathname: string,
    method: string,
    init?: RequestInit,
  ) => Response | null | Promise<Response | null>;
}

/** Spies on `window.fetch` with a shared `/api/local` + `/api/features` + `/api/users/me` router. */
export function mockCloudApi(options: MockCloudOptions = {}) {
  const {
    mode = "cloud",
    features = DEFAULT_FEATURES,
    me = { username: "ada", email: "ada@example.com" },
    answers = {},
    handle,
  } = options;
  const requested: string[] = [];

  vi.spyOn(window, "fetch").mockImplementation(async (input, init) => {
    const raw = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const { pathname } = new URL(raw, window.location.href);
    const method = init?.method ?? "GET";
    requested.push(`${method} ${pathname}`);

    const custom = await handle?.(pathname, method, init);
    if (custom) return custom;

    if (pathname === "/api/local") return Response.json({ mode, version: "0.1.0" });
    if (pathname === "/api/features") return Response.json(features);

    const account = await me;
    if (!account) return Response.json({ error: "sign in" }, { status: 401 });
    if (pathname === "/api/users/me") return Response.json(account);
    if (method === "GET" && pathname in answers) return Response.json(answers[pathname]);
    return Response.json({ error: "not found" }, { status: 404 });
  });

  return { requested };
}

/** Mounts `<App />` at `path` against `mockCloudApi`. */
export function mountApp(
  path: string,
  options: MockCloudOptions & { products?: readonly Product[] } = {},
) {
  const { products, ...api } = options;
  const { requested } = mockCloudApi(api);
  const history = memoryHistory(path);
  render(() => <App history={history} {...(products ? { products } : {})} />);
  return { history, requested };
}

export const navigateTo = async (history: MemoryHistoryAdapter, path: string) => {
  history.set({ value: path });
  await expect.poll(() => history.get()).toBe(path);
  flush();
};
