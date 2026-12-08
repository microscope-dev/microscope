import { createContext, useContext } from "solid-js";

import { ApiError, getJson, isRecord } from "../api";

/** The signed-in person, from GET /api/users/me. */
export interface Account {
  username: string;
  email: string;
  emailConfirmed: boolean;
  /** Unix seconds when the account was created, when provided by services. */
  createdAt: number | null;
  superAdmin: boolean;
}

export function parseAccount(body: unknown): Account {
  if (
    !isRecord(body) ||
    typeof body.username !== "string" ||
    typeof body.email !== "string" ||
    (body.email_confirmed !== undefined && typeof body.email_confirmed !== "boolean") ||
    (body.created_at !== undefined && typeof body.created_at !== "number") ||
    (body.super_admin !== undefined && typeof body.super_admin !== "boolean")
  ) {
    throw new Error("GET /api/users/me answered with an unexpected shape");
  }
  return {
    username: body.username,
    email: body.email,
    emailConfirmed: body.email_confirmed ?? false,
    createdAt: body.created_at ?? null,
    superAdmin: body.super_admin ?? false,
  };
}

/** The signed-in account, or null when nobody is signed in. */
export async function fetchAccount(): Promise<Account | null> {
  try {
    return parseAccount(await getJson("/api/users/me"));
  } catch (error) {
    if (error instanceof ApiError && error.status === 401) {
      return null;
    }
    throw error;
  }
}

/** Ends this browser's session. A session that already ended is as good as one ended now. */
export async function signOut(): Promise<void> {
  try {
    await getJson("/api/logout", { method: "POST" });
  } catch (error) {
    if (!(error instanceof ApiError && error.status === 401)) {
      throw error;
    }
  }
}

/** Who is signed in, shared by the shell and every page that needs to know. */
export interface Session {
  /** The signed-in account, null when nobody is, and undefined until services has answered. */
  account(): Account | null | undefined;
  /** Asks services again, after something signed in or out. */
  refresh(): Promise<Account | null>;
  /**
   * Forgets the account, after signing out. Leave the page in the same step: a page behind
   * sign-in that sees nobody signed in first sends you to sign in with a way back to it.
   */
  signedOut(): void;
}

export const SessionContext = createContext<Session>();

export function useSession(): Session {
  const session = useContext(SessionContext);
  if (!session) {
    throw new Error("useSession needs a SessionContext above it");
  }
  return session;
}
