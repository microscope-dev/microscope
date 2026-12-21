import { fetchOrgs } from "../orgs/api";
import { bool, type Checked, get, list, nullable, num, oneOf, record, str } from "../orgs/shape";

export interface Owner {
  org: number | null;
  name: string;
}

export async function fetchOwners() {
  const orgs = await fetchOrgs();
  return [
    { org: null, name: "Personal", canCreateProject: true },
    ...orgs.map(({ id, name, role }) => ({ org: id, name, canCreateProject: role === "owner" })),
  ];
}

const capture = record({
  id: num,
  name: str,
  projectName: str,
  byteLen: num,
  uploadedBy: nullable(str),
  createdAt: num,
});

export const fetchCaptures = (org: number) =>
  get(
    org === 0 ? "/api/captures" : `/api/captures?org=${org}`,
    record({ orgId: num, captures: list(capture) }),
  );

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
