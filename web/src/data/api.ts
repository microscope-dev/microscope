import { sendJson } from "../api";
import {
  bool,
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

/**
 * The /api/data endpoints. Each takes an org; null means the signed-in person's own account,
 * which services keeps as a personal org.
 */
export type Owner = number | null;

export const TABS = ["collection", "privacy", "symbols", "storage"] as const;
export type DataTab = (typeof TABS)[number];

export const TAB_LABEL: Record<DataTab, string> = {
  collection: "Collection",
  privacy: "Privacy",
  symbols: "Symbols",
  storage: "Storage",
};

function query(owner: Owner, extra: Record<string, string> = {}): string {
  const params = new URLSearchParams(extra);
  if (owner !== null) {
    params.set("org", String(owner));
  }
  const text = params.toString();
  return text === "" ? "" : `?${text}`;
}

/** The orgId field every write takes, left out for a personal account. */
const orgField = (owner: Owner) => (owner === null ? {} : { orgId: owner });

const dataProject = record({ id: num, name: str, isUnassigned: bool });
export type DataProject = Checked<typeof dataProject>;

const service = record({
  id: num,
  name: str,
  projectName: str,
  matchedBy: str,
  machines: num,
  processesNow: num,
  versionsRunning: list(str),
});
export type Service = Checked<typeof service>;

export const RULE_KINDS = ["process", "container", "image", "unit"] as const;
export type RuleKind = (typeof RULE_KINDS)[number];

const routingRule = record({
  id: num,
  kind: oneOf(...RULE_KINDS),
  pattern: str,
  action: oneOf("record", "exclude"),
  projectId: nullable(num),
  projectName: nullable(str),
  serviceName: nullable(str),
});
export type RoutingRule = Checked<typeof routingRule>;

const unassigned = record({
  program: str,
  machines: num,
  processesNow: num,
  matchedBy: str,
  buildId: nullable(str),
});
export type Unassigned = Checked<typeof unassigned>;

const unknownProjectItem = record({ name: str, machines: num });
export type UnknownProjectItem = Checked<typeof unknownProjectItem>;

const optional =
  <T>(check: (value: unknown) => value is T) =>
  (value: unknown): value is T | undefined =>
    value === undefined || check(value);

const services = record({
  isOwner: bool,
  projects: list(dataProject),
  services: list(service),
  rules: list(routingRule),
  unassigned: list(unassigned),
  unknownProjects: optional(list(unknownProjectItem)),
});
export type Services = Checked<typeof services>;

export const fetchServices = (owner: Owner) => get(`/api/data/services${query(owner)}`, services);

export interface NewRule {
  kind: RuleKind;
  pattern: string;
  action: "record" | "exclude";
  projectId: number | null;
  serviceName: string | null;
}

export const createRule = (owner: Owner, rule: NewRule) =>
  send("POST", "/api/data/rules", { ...orgField(owner), ...rule }, routingRule);
export const deleteRule = async (id: number) => {
  await sendJson("DELETE", `/api/data/rules/${id}`);
};
export const assignUnassigned = async (
  owner: Owner,
  program: Unassigned,
  projectId: number,
  serviceName: string,
) => {
  await sendJson("POST", "/api/data/unassigned/assign", {
    ...orgField(owner),
    program: program.program,
    projectId,
    serviceName,
    buildId: program.buildId,
  });
};
export const stopUnassigned = async (owner: Owner, program: string) => {
  await sendJson("POST", "/api/data/unassigned/stop", { ...orgField(owner), program });
};

export const PRESETS = ["prod", "dev", "max"] as const;
export type Preset = (typeof PRESETS)[number];

const policy = record({
  projectId: num,
  projectName: str,
  canWrite: bool,
  environment: str,
  preset: str,
  timeUnit: str,
  machines: nullable(num),
  totalMachines: num,
  estimatedBytesPerDay: num,
});
export type Policy = Checked<typeof policy>;

const burst = record({
  id: num,
  projectName: str,
  environment: nullable(str),
  machineCount: num,
  preset: str,
  durationSecs: num,
  /** Unix seconds. */
  endsAt: num,
  active: bool,
  sessionId: nullable(num),
});
export type Burst = Checked<typeof burst>;

const recording = record({
  isOwner: bool,
  policies: list(policy),
  totalEstimatedBytesPerDay: num,
  limitWarnings: list(str),
  machines: list(record({ id: num, hostname: str, environment: str })),
  bursts: list(burst),
});
export type Recording = Checked<typeof recording>;

export const fetchRecording = (owner: Owner) =>
  get(`/api/data/recording${query(owner)}`, recording);
export const setPolicy = async (
  owner: Owner,
  change: { projectId: number; environment: string; preset: Preset; machines: number | null },
) => {
  await sendJson("PUT", "/api/data/recording/policy", { ...orgField(owner), ...change });
};
export const startBurst = (
  owner: Owner,
  wanted: {
    projectId: number;
    environment: string | null;
    preset: "dev" | "max";
    durationSecs: number;
  },
) => send("POST", "/api/data/recording/bursts", { ...orgField(owner), ...wanted }, burst);

export const ACTIONS = ["redact", "hash", "mask", "drop-field", "drop-record"] as const;
export type Action = (typeof ACTIONS)[number];

const builtin = record({
  name: str,
  action: str,
  fields: list(str),
  enabled: bool,
  locked: bool,
});
export type Builtin = Checked<typeof builtin>;

const privacyRule = record({
  id: num,
  name: str,
  fields: list(str),
  pattern: str,
  action: str,
  projectName: nullable(str),
});
export type PrivacyRule = Checked<typeof privacyRule>;

const privacy = record({
  isOwner: bool,
  fieldClasses: list(str),
  builtins: list(builtin),
  rules: list(privacyRule),
  counts: list(record({ rule: str, field: str, fired: num })),
});
export type Privacy = Checked<typeof privacy>;

export const fetchPrivacy = (owner: Owner) => get(`/api/data/privacy${query(owner)}`, privacy);
export const setBuiltins = async (owner: Owner, enabled: string[]) => {
  await sendJson("PUT", "/api/data/privacy/builtins", {
    ...orgField(owner),
    enabledBuiltins: enabled,
  });
};

export interface Draft {
  name: string;
  fields: string[];
  pattern: string;
  action: Action;
}

export const createPrivacyRule = (owner: Owner, draft: Draft) =>
  send("POST", "/api/data/privacy/rules", { ...orgField(owner), ...draft }, privacyRule);
export const deletePrivacyRule = async (id: number) => {
  await sendJson("DELETE", `/api/data/privacy/rules/${id}`);
};

const preview = record({
  outcome: oneOf("kept", "replaced", "drop-field", "drop-record"),
  output: str,
  matches: list(record({ rule: str, count: num })),
});
export type Preview = Checked<typeof preview>;

export const previewPrivacy = (
  owner: Owner,
  sample: { field: string; text: string; draft: Draft | null },
) =>
  send(
    "POST",
    "/api/data/privacy/preview",
    { ...orgField(owner), field: sample.field, text: sample.text, draftRule: sample.draft },
    preview,
  );

const storage = record({
  isOwner: bool,
  detailDays: num,
  sumsMonths: num,
  sessionDays: num,
  pinCapBytes: num,
  pinnedBytes: num,
  pinnedSessionCount: num,
});
export type Storage = Checked<typeof storage>;

export const fetchStorage = (owner: Owner) => get(`/api/data/storage${query(owner)}`, storage);
export const updateStorage = (owner: Owner, change: { sessionDays: number }) =>
  send("PATCH", "/api/data/storage", { ...orgField(owner), ...change }, storage);

const symbolToken = record({
  id: num,
  projectName: str,
  name: str,
  tokenPrefix: str,
  createdAt: num,
  lastUsedAt: nullable(num),
});
export type SymbolToken = Checked<typeof symbolToken>;

const build = record({
  buildId: str,
  projectName: str,
  serviceName: str,
  modulePath: str,
  status: str,
  sharePercent: num,
  uploadCommand: str,
});
export type Build = Checked<typeof build>;

const symbols = record({
  isOwner: bool,
  serverUrl: str,
  projects: list(record({ id: num, name: str, canWrite: bool })),
  missingSummary: record({ missingBuildCount: num, missingTimePercent: num }),
  builds: list(build),
  tokens: list(symbolToken),
});
export type Symbols = Checked<typeof symbols>;

export const fetchSymbols = (owner: Owner) => get(`/api/data/symbols${query(owner)}`, symbols);

const minted = record({ id: num, name: str, token: str, tokenPrefix: str, projectName: str });
export type Minted = Checked<typeof minted>;

export const mintSymbolToken = (owner: Owner, projectId: number, name: string) =>
  send("POST", "/api/data/symbols/tokens", { ...orgField(owner), projectId, name }, minted);
export const revokeSymbolToken = async (id: number) => {
  await sendJson("DELETE", `/api/data/symbols/tokens/${id}`);
};
