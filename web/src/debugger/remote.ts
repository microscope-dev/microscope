import { sendJson } from "../api";
import { get, list, num, oneOf, record, send, str, type Checked } from "../orgs/shape";

const optional =
  <T>(check: (value: unknown) => value is T) =>
  (value: unknown): value is T | undefined =>
    value === undefined || check(value);

const remoteSession = record({
  id: num,
  machine: num,
  hostname: str,
  pid: num,
  project: num,
  state: oneOf("pending", "attached", "ended"),
  reason: optional(str),
  role: oneOf("control", "view"),
  started_by: str,
  started_at: num,
});
/** A remote debug session as services describes it to the person asking. */
export type RemoteSession = Checked<typeof remoteSession>;

const path = (id: string | number) => `/api/debug/sessions/${encodeURIComponent(String(id))}`;

const readyMachine = record({ id: num, hostname: str, org_id: num });
/** A connected machine that has opted in to remote debugging. */
export type ReadyMachine = Checked<typeof readyMachine>;

export const fetchReadyMachines = () => get("/api/debug/machines", list(readyMachine));

export const fetchRemoteSession = (id: string) => get(path(id), remoteSession);

/** Attaches to a process on a machine. services answers once the agent has attached. */
export const startRemote = (machine: number, project: number, pid: number) =>
  send("POST", "/api/debug/sessions", { machine, project, pid }, record({ id: num }));

/** Detaches. The program keeps running. */
export const detachRemote = async (id: string | number) => {
  await sendJson("POST", `${path(id)}/end`);
};
