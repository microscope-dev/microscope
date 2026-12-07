import { getJson, isRecord, sendJson } from "../api";

/** One single-use signup invite code. Timestamps are Unix seconds. */
export interface InviteCode {
  id: number;
  code: string;
  note: string;
  createdBy: string | null;
  createdAt: number;
  usedBy: string | null;
  usedByEmail: string | null;
  usedAt: number | null;
  revokedAt: number | null;
}

const num = (value: unknown): value is number => typeof value === "number";
const str = (value: unknown): value is string => typeof value === "string";
const maybeNum = (value: unknown): value is number | null => value === null || num(value);
const maybeStr = (value: unknown): value is string | null => value === null || str(value);

function parseInviteCode(body: unknown, what: string): InviteCode {
  if (
    !isRecord(body) ||
    !num(body.id) ||
    !str(body.code) ||
    !str(body.note) ||
    !maybeStr(body.created_by ?? null) ||
    !num(body.created_at) ||
    !maybeStr(body.used_by ?? null) ||
    !maybeStr(body.used_by_email ?? null) ||
    !maybeNum(body.used_at ?? null) ||
    !maybeNum(body.revoked_at ?? null)
  ) {
    throw new Error(`${what} answered with an unexpected shape`);
  }
  return {
    id: body.id,
    code: body.code,
    note: body.note,
    createdBy: (body.created_by as string | null | undefined) ?? null,
    createdAt: body.created_at,
    usedBy: (body.used_by as string | null | undefined) ?? null,
    usedByEmail: (body.used_by_email as string | null | undefined) ?? null,
    usedAt: (body.used_at as number | null | undefined) ?? null,
    revokedAt: (body.revoked_at as number | null | undefined) ?? null,
  };
}

export async function fetchInviteCodes(): Promise<InviteCode[]> {
  const what = "GET /api/admin/invite-codes";
  const body = await getJson("/api/admin/invite-codes");
  if (!Array.isArray(body)) {
    throw new TypeError(`${what} answered with an unexpected shape`);
  }
  return body.map((item) => parseInviteCode(item, what));
}

export async function createInviteCode(note: string): Promise<InviteCode> {
  const body = await sendJson("POST", "/api/admin/invite-codes", { note: note.trim() });
  return parseInviteCode(body, "POST /api/admin/invite-codes");
}

export async function createInviteCodesBulk(count: number, note: string): Promise<InviteCode[]> {
  const what = "POST /api/admin/invite-codes/bulk";
  const body = await sendJson("POST", "/api/admin/invite-codes/bulk", {
    count,
    note: note.trim(),
  });
  if (!Array.isArray(body)) {
    throw new TypeError(`${what} answered with an unexpected shape`);
  }
  return body.map((item) => parseInviteCode(item, what));
}

export async function revokeInviteCode(id: number): Promise<void> {
  await getJson(`/api/admin/invite-codes/${id}`, { method: "DELETE" });
}

export function formatUnixDay(seconds: number): string {
  return new Date(seconds * 1000).toLocaleDateString(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
  });
}
