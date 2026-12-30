/** The status of a request that got no answer: the network or the server is down. */
export const NO_ANSWER = 0;

export class ApiError extends Error {
  readonly status: number;
  /** What the server said went wrong, from its `{"error": ...}` body. */
  readonly detail: string | null;
  /** Seconds the server asked us to wait, from Retry-After. */
  readonly retryAfter: number | null;

  constructor(
    status: number,
    message: string,
    detail: string | null = null,
    retryAfter: number | null = null,
  ) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.detail = detail;
    this.retryAfter = retryAfter;
  }
}

/** The ApiError for a non-2xx answer, with services' message and Retry-After. */
export async function failure(response: Response, label: string): Promise<ApiError> {
  let detail: string | null = null;
  try {
    const body = (await response.json()) as unknown;
    if (isRecord(body) && typeof body.error === "string") {
      detail = body.error;
    }
  } catch {
    // Not JSON, such as a proxy's error page; the status says enough.
  }
  const wait = Number(response.headers.get("Retry-After"));
  return new ApiError(
    response.status,
    `${label}: ${response.status}`,
    detail,
    Number.isInteger(wait) && wait > 0 ? wait : null,
  );
}

const unauthorized = new Set<() => void>();

/** Hears every 401, so the app notices a session that ended while a page was open. */
export function onUnauthorized(listener: () => void): () => void {
  unauthorized.add(listener);
  return () => unauthorized.delete(listener);
}

/** Tells the app services answered 401, for requests made without getJson. */
export function reportUnauthorized(): void {
  for (const listener of unauthorized) {
    listener();
  }
}

const QUIET_401 = new Set(["/api/users/me", "/api/logout"]);

/** Fetches from the server the page came from, checking 401 and non-2xx answers. */
export async function fetchApi(
  path: string,
  init?: RequestInit,
  label?: string,
): Promise<Response> {
  const tag = label ?? `${init?.method ?? "GET"} ${path}`;
  let response: Response;
  try {
    response = await fetch(path, {
      ...init,
      headers: { Accept: "application/json", ...init?.headers },
      credentials: "same-origin",
    });
  } catch (error) {
    if (error instanceof DOMException && error.name === "AbortError") {
      throw error;
    }
    throw new ApiError(NO_ANSWER, `${tag}: no answer`);
  }
  // These answer 401 whenever nobody is signed in, and their callers handle that.
  if (response.status === 401 && !QUIET_401.has(path)) {
    reportUnauthorized();
  }
  if (!response.ok) {
    throw await failure(response, tag);
  }
  return response;
}

/** Fetches JSON from the server the page came from. Any non-2xx answer throws an ApiError. */
export async function getJson(path: string, init?: RequestInit): Promise<unknown> {
  const response = await fetchApi(path, init);
  const text = await response.text();
  return text === "" ? null : (JSON.parse(text) as unknown);
}

/** Sends a JSON body and returns the JSON answer, or null for an empty one. */
export function sendJson(
  method: "POST" | "PUT" | "PATCH" | "DELETE",
  path: string,
  body?: unknown,
): Promise<unknown> {
  return getJson(path, {
    method,
    ...(body === undefined
      ? {}
      : { headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }),
  });
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
