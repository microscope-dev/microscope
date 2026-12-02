import { createContext, useContext } from "solid-js";

import { ApiError, getJson, isRecord } from "./api";

/** What services offers, from GET /api/features. */
export interface Features {
  email: boolean;
  totp: boolean;
  passkeys: boolean;
  agents: boolean;
  sso: { google: boolean; github: boolean; saml: boolean };
}

/** What `microscope web` serves, from GET /api/local. */
export interface LocalInfo {
  version: string;
  /** What this page's link lets it do, or null when it was opened without one. */
  role: "control" | "view" | null;
  /** File names of the captures `microscope web a.usprof [b.usprof]` serves, by number. */
  captures: readonly string[];
}

/**
 * The one app runs in two places. Local mode is `microscope web` on localhost with no cloud
 * calls; cloud mode is services at microscope.dev. Pages read this to hide what the server
 * they run on cannot do.
 */
export type Runtime = { mode: "local"; local: LocalInfo } | { mode: "cloud"; features: Features };

const bool = (value: unknown): value is boolean => typeof value === "boolean";

export function parseFeatures(body: unknown): Features {
  const sso = isRecord(body) ? body.sso : undefined;
  if (
    !isRecord(body) ||
    !bool(body.email) ||
    !bool(body.totp) ||
    !bool(body.passkeys) ||
    !bool(body.agents) ||
    !isRecord(sso) ||
    !bool(sso.google) ||
    !bool(sso.github) ||
    !bool(sso.saml)
  ) {
    throw new Error("GET /api/features answered with an unexpected shape");
  }
  return {
    email: body.email,
    totp: body.totp,
    passkeys: body.passkeys,
    agents: body.agents,
    sso: { google: sso.google, github: sso.github, saml: sso.saml },
  };
}

export function parseLocal(body: unknown): LocalInfo {
  const role = body !== null && typeof body === "object" ? (body as { role?: unknown }).role : null;
  if (
    !isRecord(body) ||
    body.mode !== "local" ||
    typeof body.version !== "string" ||
    !(role === undefined || role === null || role === "control" || role === "view")
  ) {
    throw new Error("GET /api/local answered with an unexpected shape");
  }
  const captures = body.captures ?? [];
  if (!Array.isArray(captures) || !captures.every((name) => typeof name === "string")) {
    throw new Error("GET /api/local answered with an unexpected shape");
  }
  return { version: body.version, role: role ?? null, captures };
}

/**
 * Asks both endpoints at once. Only the local server answers /api/local, and services answers
 * it with 404, so a 404 there means cloud mode.
 */
export async function detectRuntime(): Promise<Runtime> {
  const [local, features] = await Promise.allSettled([
    getJson("/api/local"),
    getJson("/api/features"),
  ]);
  if (local.status === "fulfilled") {
    return { mode: "local", local: parseLocal(local.value) };
  }
  if (!(local.reason instanceof ApiError && local.reason.status === 404)) {
    throw local.reason;
  }
  if (features.status === "rejected") {
    throw features.reason;
  }
  return { mode: "cloud", features: parseFeatures(features.value) };
}

export const RuntimeContext = createContext<Runtime>();

export function useRuntime(): Runtime {
  const runtime = useContext(RuntimeContext);
  if (!runtime) {
    throw new Error("useRuntime needs a RuntimeContext above it");
  }
  return runtime;
}
