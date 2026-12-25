import { isRecord, sendJson } from "../api";
import type { Owner } from "../home/api";
import type { Org } from "../orgs/api";
import {
  bool,
  type Check,
  type Checked,
  get,
  list,
  nullable,
  num,
  oneOf,
  record,
  send,
  str,
} from "../orgs/shape";

/** How services names an agent's state. People see online and stale for live and quiet. */
export const STATES = ["live", "quiet", "stopped", "revoked"] as const;
export type MachineState = (typeof STATES)[number];

export const STATE_LABEL: Record<MachineState, string> = {
  live: "Online",
  quiet: "Stale",
  stopped: "Stopped",
  revoked: "Revoked",
};

/** The Linux capabilities the agent reports, in the order badges show them. */
export const CAPABILITIES = ["bpf", "perfmon", "sys_ptrace", "sys_admin"] as const;
export type Capability = (typeof CAPABILITIES)[number];

export const CAPABILITY_LABEL: Record<Capability, string> = {
  bpf: "BPF",
  perfmon: "PERFMON",
  sys_ptrace: "SYS_PTRACE",
  sys_admin: "SYS_ADMIN",
};

/** What each capability lets the agent record, for the badges' explanations. */
export const CAPABILITY_USE: Record<Capability, string> = {
  bpf: "syscalls and off-CPU time",
  perfmon: "CPU profiles",
  sys_ptrace: "reading other processes",
  sys_admin: "everything the others allow",
};

/** Services sends this key for the environment tag, which it filters on separately. */
export const ENVIRONMENT = "environment";

const state = oneOf(...STATES);
const tags: Check<Record<string, string>> = (value): value is Record<string, string> =>
  isRecord(value) && Object.values(value).every((each) => typeof each === "string");
const keyRef = nullable(record({ id: num, name: str }));
const capabilities = nullable(list(str));
const optional =
  <T>(check: Check<T>): Check<T | undefined> =>
  (value): value is T | undefined =>
    value === undefined || check(value);

const overview = record({
  org_id: num,
  role: oneOf("owner", "member"),
  agents_on: bool,
  total: record({ live: num, quiet: num, stopped: num, revoked: num }),
  /** One per environment, where "" is machines without one. */
  groups: list(
    record({
      environment: str,
      live: num,
      quiet: num,
      stopped: num,
      enrolled_24h: num,
      went_quiet_24h: num,
      stopped_24h: num,
    }),
  ),
  environments: list(str),
  tags: (value: unknown): value is Record<string, string[]> =>
    isRecord(value) && Object.values(value).every((each) => list(str)(each)),
});
export type Overview = Checked<typeof overview>;

const machine = record({
  id: num,
  hostname: str,
  state,
  primary_ip: nullable(str),
  tags,
  agent_version: str,
  created_at: num,
  last_seen_at: num,
  key: keyRef,
  capabilities,
  region: nullable(str),
  node: nullable(str),
  warnings: list(str),
});
export type Machine = Checked<typeof machine>;

const machineList = record({ machines: list(machine), next: nullable(str) });
export type MachineList = Checked<typeof machineList>;

const iface = record({
  name: str,
  kind: optional(str),
  state: optional(str),
  mac: optional(str),
  addresses: optional(list(str)),
});

/** The agent's own report of its host. Every part is optional: old agents send less. */
const inventory = record({
  cloud: optional(
    record({
      provider: str,
      region: optional(str),
      zone: optional(str),
      instance_type: optional(str),
      instance_id: optional(str),
    }),
  ),
  kubernetes: optional(record({ node: optional(str), node_ips: optional(list(str)) })),
  network: optional(record({ interfaces: list(iface), own_namespace: optional(bool) })),
  system: optional(
    record({
      kernel: optional(str),
      os: optional(str),
      arch: optional(str),
      cpus: optional(num),
      memory_mib: optional(num),
    }),
  ),
  capabilities: optional(list(str)),
  container: optional(record({ runtime: str, host_pids: bool })),
});
export type Inventory = Checked<typeof inventory>;

const event = record({ kind: str, count: num, first_at: num, last_at: num });
export type MachineEvent = Checked<typeof event>;

const recordedProgram = record({
  program: str,
  project_id: num,
  project_name: str,
  is_unassigned: bool,
  service_name: nullable(str),
  processes_now: num,
  matched_by: str,
  last_seen_at: num,
});
export type RecordedProgram = Checked<typeof recordedProgram>;

const detail = record({
  id: num,
  org_id: num,
  hostname: str,
  state,
  fingerprint: str,
  tags,
  agent_version: str,
  primary_ip: nullable(str),
  egress_ip: nullable(str),
  created_at: num,
  last_seen_at: num,
  revoked_at: nullable(num),
  key: keyRef,
  inventory,
  events: list(event),
  warnings: list(str),
  recorded_programs: optional(list(recordedProgram)),
  sample_rate_hz: optional(nullable(num)),
  samples_15m: optional(num),
  agent_cpu_percent: optional(nullable(num)),
  cpu_limit_percent: optional(nullable(num)),
  unknown_projects: optional(list(str)),
});
export type Detail = Checked<typeof detail>;

const enrollmentKey = record({
  id: num,
  name: str,
  tags,
  live: num,
  unrevoked: num,
  uses: num,
  max_uses: nullable(num),
  created_at: num,
  created_by: nullable(str),
  expires_at: nullable(num),
  last_used_at: nullable(num),
  revoked_at: nullable(num),
});
export type EnrollmentKey = Checked<typeof enrollmentKey>;

const createdKey = (value: unknown): value is EnrollmentKey & { enroll_url: string | null } =>
  enrollmentKey(value) && nullable(str)((value as { enroll_url?: unknown }).enroll_url);

/** Who owns the machines on a page: an org, or null for the person's own. */
export type OwnerId = number | null;

/**
 * The owner picker's options; 0 is Personal. The org in the URL is always one of them, even
 * before the orgs load or when the person is not in it, so the picker never claims a different
 * owner and Personal can still be picked.
 */
export function ownerChoices(
  orgs: readonly Org[] | null,
  value: OwnerId,
  ownersOnly: boolean,
): { value: number; label: string }[] {
  const choices = [
    { value: 0, label: "Personal" },
    ...(orgs ?? [])
      .filter((org) => !ownersOnly || org.role === "owner" || org.id === value)
      .map((org) => ({ value: org.id, label: org.name })),
  ];
  if (value !== null && !choices.some((choice) => choice.value === value)) {
    choices.push({ value, label: `Organization ${value}` });
  }
  return choices;
}

const withQuery = (path: string, params: Record<string, string | number | null>) => {
  const kept = Object.entries(params).flatMap(([key, value]) =>
    value === null || value === "" ? [] : [[key, String(value)]],
  );
  return kept.length === 0 ? path : `${path}?${new URLSearchParams(kept).toString()}`;
};

export const fetchOverview = (org: OwnerId) => get(withQuery("/api/fleet", { org }), overview);

export async function fetchFleetOverview(owners: readonly Owner[]) {
  const fleets = await Promise.all(owners.map((owner) => fetchOverview(owner.org)));
  const total = { live: 0, quiet: 0, stopped: 0, revoked: 0 };
  const environments = new Set<string>();
  const choices = new Set<string>();
  for (const fleet of fleets) {
    for (const status of STATES) {
      total[status] += fleet.total[status];
    }
    for (const env of fleet.environments) {
      // An empty environment means untagged, not a selectable filter.
      if (env !== "") {
        environments.add(env);
      }
    }
    for (const [key, values] of Object.entries(fleet.tags)) {
      for (const value of values) {
        choices.add(`${key}=${value}`);
      }
    }
  }
  return {
    agents_on: fleets.every((fleet) => fleet.agents_on),
    total,
    environments: [...environments].toSorted(),
    tags: [...choices].toSorted(),
  };
}

export interface Look {
  org: OwnerId;
  q: string;
  state: MachineState | "any";
  capability: Capability | null;
  environment: string | null;
  /** Tag filters other than environment, as services wants them: k=v,k2=v2. */
  tags: string;
  key: number | null;
  after: string | null;
  limit: number;
}

export const fetchMachines = (look: Look) =>
  get(
    withQuery("/api/fleet/machines", {
      org: look.org,
      q: look.q.trim(),
      state: look.state,
      capability: look.capability,
      environment: look.environment,
      tags: look.tags,
      key: look.key,
      after: look.after,
      limit: look.limit,
    }),
    machineList,
  );

/**
 * Follows services' cursor page by page, since each page needs the one before it. Stops at
 * `most` machines, or early once the signal aborts because nobody will see the answer.
 */
export async function everyPage(
  look: Look,
  most: number,
  signal: AbortSignal,
  machines: Machine[] = [],
): Promise<{ machines: Machine[]; more: boolean }> {
  const page = await fetchMachines(look);
  machines.push(...page.machines);
  if (page.next === null || machines.length >= most || signal.aborted) {
    return { machines, more: page.next !== null };
  }
  return everyPage({ ...look, after: page.next }, most, signal, machines);
}

export type OwnedMachine = Machine & { owner: string };

export async function fetchFleetMachines(
  owners: readonly Owner[],
  look: Omit<Look, "org">,
  most: number,
  signal: AbortSignal,
) {
  const lists = await Promise.all(
    owners.map(async (owner) => {
      const page = await everyPage({ ...look, org: owner.org }, most, signal);
      return {
        machines: page.machines.map((row) => ({ ...row, owner: owner.name })),
        more: page.more,
      };
    }),
  );
  // Match the service's cursor order across owners before applying the display limit.
  const machines = lists
    .flatMap((page) => page.machines)
    .toSorted((a, b) => {
      const left = a.hostname.toLowerCase();
      const right = b.hostname.toLowerCase();
      return left === right ? a.id - b.id : left < right ? -1 : 1;
    });
  return {
    machines: machines.slice(0, most),
    more: machines.length > most || lists.some((page) => page.more),
  };
}

export const fetchMachine = (id: number) => get(`/api/fleet/machines/${id}`, detail);

export const revokeMachine = async (id: number) => {
  await sendJson("POST", `/api/fleet/machines/${id}/revoke`);
};

export const fetchKeys = (org: OwnerId) =>
  get(withQuery("/api/fleet/keys", { org }), list(enrollmentKey));

export const createKey = (org: OwnerId, name: string, keyTags: Record<string, string>) =>
  send(
    "POST",
    "/api/fleet/keys",
    { ...(org === null ? {} : { org_id: org }), name, tags: keyTags },
    createdKey,
  );

export const revokeKey = (id: number, machines: boolean) =>
  send("POST", `/api/fleet/keys/${id}/revoke`, { machines }, record({ revoked_machines: num }));

/**
 * Reads "team=payments, cluster=eu1" into tags. Returns an error to show for text services
 * would refuse, so a typo is caught before the key exists.
 */
export function parseTags(text: string): { tags: Record<string, string> } | { error: string } {
  const parsed: Record<string, string> = {};
  for (const part of text.split(",")) {
    const pair = part.trim();
    if (pair === "") {
      continue;
    }
    const at = pair.indexOf("=");
    const key = pair.slice(0, at).trim();
    const value = pair.slice(at + 1).trim();
    if (at < 1 || value === "") {
      return { error: `Write tags as key=value pairs split by commas, not "${pair}".` };
    }
    if (key === ENVIRONMENT) {
      return { error: "Pick the environment above instead of as a tag." };
    }
    parsed[key] = value;
  }
  return { tags: parsed };
}

/**
 * A name for a key made without one. Names are unique per org, so random bytes follow the
 * time, which alone repeats when two keys are made within a second.
 */
export const defaultKeyName = (env: string, now: Date, random: Uint8Array) =>
  `${env} ${now.toISOString().slice(0, 19).replace("T", " ")} ${[...random]
    .map((byte) => byte.toString(16).padStart(2, "0"))
    .join("")}`;

/** The shell command that enrolls this machine, with the secret quoted for any shell. */
export const enrollCommand = (enrollUrl: string) =>
  `MICROSCOPE_ENROLL='${enrollUrl}' microscope agent run`;

/** "3 minutes ago" from epoch seconds, against now in milliseconds. */
export function ago(seconds: number, nowMs: number): string {
  const delta = Math.max(0, Math.round(nowMs / 1000 - seconds));
  if (delta < 60) {
    return delta < 5 ? "just now" : `${delta} seconds ago`;
  }
  const units: readonly [number, string][] = [
    [86_400, "day"],
    [3_600, "hour"],
    [60, "minute"],
  ];
  const [size, name] = units.find(([each]) => delta >= each) ?? [60, "minute"];
  const count = Math.floor(delta / size);
  return `${count} ${name}${count === 1 ? "" : "s"} ago`;
}

/** Human-readable realized sample rate over the last 15 minutes. */
export function formatSampleRate(hz: number | null | undefined, samples15m?: number): string {
  if (hz !== null && hz !== undefined && Number.isFinite(hz)) {
    const rate = hz >= 10 ? Math.round(hz) : Math.round(hz * 10) / 10;
    return samples15m === undefined
      ? `${rate} /s`
      : `${rate} /s (${samples15m.toLocaleString("en-US")} in 15m)`;
  }
  if (samples15m === 0) {
    return "0 /s (no samples in 15m)";
  }
  return "—";
}

/** Human-readable agent CPU cost, with configured budget limit when set. */
export function formatAgentCpu(
  percent: number | null | undefined,
  limitPercent: number | null | undefined,
): string {
  const limit =
    limitPercent !== null && limitPercent !== undefined && Number.isFinite(limitPercent)
      ? ` (limit ${limitPercent}%)`
      : "";
  if (percent !== null && percent !== undefined && Number.isFinite(percent)) {
    const rounded = Math.round(percent * 10) / 10;
    return `${rounded}% of 1 core${limit}`;
  }
  return limit ? `—${limit}` : "—";
}
