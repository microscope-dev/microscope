import { fetchSessions, type Session } from "../fleet/saved";
import { fetchOverview, type Overview } from "../machines/api";
import { fetchOrgs, type Org } from "../orgs/api";
import { bool, type Checked, get, list, nullable, num, oneOf, record, str } from "../orgs/shape";

/** Whose things Home shows: the person's own (org null), then each org they are in. */
export interface Owner {
  org: number | null;
  name: string;
}

export async function fetchOwners(): Promise<Owner[]> {
  const orgs: Org[] = await fetchOrgs();
  return [...orgs.map((org) => ({ org: org.id, name: org.name })), { org: null, name: "Personal" }];
}

export type Fleet = { owner: Owner; overview: Overview } | { owner: Owner; error: unknown };

/** Each owner's fleet. One org failing to answer leaves the others on screen. */
export async function fetchFleets(owners: readonly Owner[]): Promise<Fleet[]> {
  const answers = await Promise.allSettled(owners.map((owner) => fetchOverview(owner.org)));
  return owners.map((owner, at) => {
    const answer = answers[at];
    return answer?.status === "fulfilled"
      ? { owner, overview: answer.value }
      : { owner, error: answer?.reason };
  });
}

export interface OwnedSession {
  owner: Owner;
  session: Session;
}

/** Every owner's investigation sessions, most recently opened first. */
export async function fetchAllSessions(owners: readonly Owner[]): Promise<OwnedSession[]> {
  const lists = await Promise.all(
    owners.map(async (owner) =>
      (await fetchSessions(owner.org ?? 0)).sessions.map((session) => ({ owner, session })),
    ),
  );
  return lists
    .flat()
    .toSorted(
      (a, b) => b.session.lastOpenedAt - a.session.lastOpenedAt || b.session.id - a.session.id,
    );
}

const debugSession = record({
  id: num,
  machine: num,
  hostname: str,
  pid: num,
  project: num,
  project_name: str,
  org: num,
  started_at: num,
  ended_at: nullable(num),
  end_reason: nullable(str),
  live: bool,
});
export type DebugSession = Checked<typeof debugSession>;

/** The debug sessions you started lately, open or ended, newest first. */
export const fetchDebugSessions = () => get("/api/debug/recent", list(debugSession));

const visited = record({
  kind: oneOf("session", "dashboard", "capture", "machine", "project", "live"),
  id: str,
  org: num,
  org_name: str,
  personal: bool,
  name: str,
  filter: nullable(str),
  visited_at: num,
});
export type Visited = Checked<typeof visited>;

export const fetchVisits = () => get("/api/users/me/visits", record({ visits: list(visited) }));
