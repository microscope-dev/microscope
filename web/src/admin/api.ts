import { sendJson } from "../api";
import { type Checked, get, list, nullish, num, record, send, str } from "../orgs/shape";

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

const rawInviteCode = record({
  id: num,
  code: str,
  note: str,
  created_by: nullish(str),
  created_at: num,
  used_by: nullish(str),
  used_by_email: nullish(str),
  used_at: nullish(num),
  revoked_at: nullish(num),
});

const toInviteCode = (body: Checked<typeof rawInviteCode>): InviteCode => ({
  id: body.id,
  code: body.code,
  note: body.note,
  createdBy: body.created_by ?? null,
  createdAt: body.created_at,
  usedBy: body.used_by ?? null,
  usedByEmail: body.used_by_email ?? null,
  usedAt: body.used_at ?? null,
  revokedAt: body.revoked_at ?? null,
});

export async function fetchInviteCodes(): Promise<InviteCode[]> {
  return (await get("/api/admin/invite-codes", list(rawInviteCode))).map((item) =>
    toInviteCode(item),
  );
}

export async function createInviteCode(note: string): Promise<InviteCode> {
  return toInviteCode(
    await send("POST", "/api/admin/invite-codes", { note: note.trim() }, rawInviteCode),
  );
}

export async function createInviteCodesBulk(count: number, note: string): Promise<InviteCode[]> {
  const rows = await send(
    "POST",
    "/api/admin/invite-codes/bulk",
    { count, note: note.trim() },
    list(rawInviteCode),
  );
  return rows.map((item) => toInviteCode(item));
}

export async function revokeInviteCode(id: number): Promise<void> {
  await sendJson("DELETE", `/api/admin/invite-codes/${id}`);
}

export function formatUnixDay(seconds: number): string {
  return new Date(seconds * 1000).toLocaleDateString(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
  });
}
