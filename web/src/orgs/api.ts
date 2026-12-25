import { sendJson } from "../api";
import { get, list, nullable, num, oneOf, type Checked, record, send, str, flag } from "./shape";

/** Project access, weakest first. Owners always have admin. */
export const PERMISSIONS = ["none", "read", "write", "admin"] as const;
export type Permission = (typeof PERMISSIONS)[number];
/** What a team can be granted; taking a team's access away removes the grant instead. */
export const GRANTS = ["read", "write", "admin"] as const;
export type Grant = (typeof GRANTS)[number];
export const ROLES = ["member", "owner"] as const;
export type Role = (typeof ROLES)[number];

export const PERMISSION_LABEL: Record<Permission, string> = {
  none: "No access",
  read: "Read",
  write: "Write",
  admin: "Admin",
};
export const ROLE_LABEL: Record<Role, string> = { owner: "Owner", member: "Member" };

const permission = oneOf(...PERMISSIONS);
const grant = oneOf(...GRANTS);
const role = oneOf(...ROLES);
const orgRef = record({ id: num, name: str });

const org = record({ id: num, name: str, base_permission: permission, role });
export type Org = Checked<typeof org>;

const member = record({ id: num, username: str, role });
export type Member = Checked<typeof member>;

const invitation = record({ user_id: num, username: str, role });
export type Invitation = Checked<typeof invitation>;

const myInvitation = record({ org: orgRef, role, invited_by: nullable(str) });
export type MyInvitation = Checked<typeof myInvitation>;

const team = record({ id: num, name: str });
export type Team = Checked<typeof team>;

const teamMember = record({ id: num, username: str });
export type TeamMember = Checked<typeof teamMember>;

const project = record({
  id: num,
  name: str,
  org: nullable(orgRef),
  permission,
  is_unassigned: flag,
});
export type Project = Checked<typeof project>;

const projectTeam = record({ team, permission: grant });
export type ProjectTeam = Checked<typeof projectTeam>;

const unknownProject = record({ name: str, machines: num });
export type UnknownProject = Checked<typeof unknownProject>;

const orgPath = (id: number) => `/api/orgs/${id}`;

export const fetchOrgs = () => get("/api/orgs", list(org));
export const fetchOrg = (id: number) => get(orgPath(id), org);
export const createOrg = (name: string) => send("POST", "/api/orgs", { name }, org);
export const updateOrg = (id: number, change: { name?: string; base_permission?: Permission }) =>
  send("PATCH", orgPath(id), change, org);
export const deleteOrg = async (id: number) => {
  await sendJson("DELETE", orgPath(id));
};

export const fetchMembers = (id: number) => get(`${orgPath(id)}/members`, list(member));
export const setRole = (id: number, user: number, to: Role) =>
  send("PATCH", `${orgPath(id)}/members/${user}`, { role: to }, member);
export const removeMember = async (id: number, user: number) => {
  await sendJson("DELETE", `${orgPath(id)}/members/${user}`);
};

export const fetchInvitations = (id: number) => get(`${orgPath(id)}/invitations`, list(invitation));
export const invite = (id: number, username: string, as: Role) =>
  send("POST", `${orgPath(id)}/invitations`, { username, role: as }, invitation);
export const cancelInvitation = async (id: number, user: number) => {
  await sendJson("DELETE", `${orgPath(id)}/invitations/${user}`);
};

export const fetchMyInvitations = () => get("/api/users/me/invitations", list(myInvitation));
export const acceptInvitation = (id: number) =>
  send("POST", `/api/invitations/${id}/accept`, undefined, org);
export const declineInvitation = async (id: number) => {
  await sendJson("POST", `/api/invitations/${id}/decline`);
};

export const fetchTeams = (id: number) => get(`${orgPath(id)}/teams`, list(team));
export const createTeam = (id: number, name: string) =>
  send("POST", `${orgPath(id)}/teams`, { name }, team);
export const renameTeam = (id: number, teamId: number, name: string) =>
  send("PATCH", `${orgPath(id)}/teams/${teamId}`, { name }, team);
export const deleteTeam = async (id: number, teamId: number) => {
  await sendJson("DELETE", `${orgPath(id)}/teams/${teamId}`);
};
export const fetchTeamMembers = (id: number, teamId: number) =>
  get(`${orgPath(id)}/teams/${teamId}/members`, list(teamMember));
export const addToTeam = async (id: number, teamId: number, user: number) => {
  await sendJson("PUT", `${orgPath(id)}/teams/${teamId}/members/${user}`);
};
export const removeFromTeam = async (id: number, teamId: number, user: number) => {
  await sendJson("DELETE", `${orgPath(id)}/teams/${teamId}/members/${user}`);
};

/** Every project the signed-in person can see, in every org. */
export const fetchProjects = () => get("/api/projects", list(project));
export const fetchUnknownProjects = (orgId?: number | null) =>
  get(
    orgId === null || orgId === undefined
      ? "/api/projects/unknown"
      : `/api/projects/unknown?org=${orgId}`,
    list(unknownProject),
  );
export const createProject = (name: string, orgId?: number | null) =>
  send(
    "POST",
    "/api/projects",
    orgId === null || orgId === undefined ? { name } : { name, org_id: orgId },
    project,
  );
export const renameProject = (id: number, name: string) =>
  send("PATCH", `/api/projects/${id}`, { name }, project);
export const deleteProject = async (id: number) => {
  await sendJson("DELETE", `/api/projects/${id}`);
};
export const fetchProjectTeams = (id: number) =>
  get(`/api/projects/${id}/teams`, list(projectTeam));
export const grantTeam = (id: number, teamId: number, to: Grant) =>
  send("PUT", `/api/projects/${id}/teams/${teamId}`, { permission: to }, projectTeam);
export const revokeTeam = async (id: number, teamId: number) => {
  await sendJson("DELETE", `/api/projects/${id}/teams/${teamId}`);
};

const samlSettings = record({
  sign_in_url: str,
  sp: record({ entity_id: str, acs_url: str, metadata_url: str, name_id_format: str }),
  idp: nullable(record({ entity_id: str, sso_url: str, certificates: list(str) })),
});
export type SamlSettings = Checked<typeof samlSettings>;

/** The org's SAML connection, or null when it has none. Owners only. */
export const fetchSaml = (id: number) => get(`${orgPath(id)}/sso`, nullable(samlSettings));
export const turnOnSaml = (id: number) =>
  send("POST", `${orgPath(id)}/sso`, undefined, samlSettings);
export const configureSaml = (
  id: number,
  idp: { entityId: string; ssoUrl: string; certificates: string[] },
) =>
  send(
    "PUT",
    `${orgPath(id)}/sso`,
    { idp_entity_id: idp.entityId, idp_sso_url: idp.ssoUrl, certificates: idp.certificates },
    samlSettings,
  );
export const turnOffSaml = async (id: number) => {
  await sendJson("DELETE", `${orgPath(id)}/sso`);
};
