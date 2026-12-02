import { ApiError, getJson, isRecord } from "../api";

/** The signed-in person, from GET /api/users/me. */
export interface Account {
  username: string;
  email: string;
}

export function parseAccount(body: unknown): Account {
  if (!isRecord(body) || typeof body.username !== "string" || typeof body.email !== "string") {
    throw new Error("GET /api/users/me answered with an unexpected shape");
  }
  return { username: body.username, email: body.email };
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

export async function signOut(): Promise<void> {
  await getJson("/api/logout", { method: "POST" });
}
