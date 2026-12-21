import { createEffect, createMemo, createSignal } from "solid-js";

import { getJson } from "../api";
import { fetchVisits } from "../home/api";
import type { IconName } from "../home/SymbolIcon";
import { visitHref, visitName, visitTypes } from "../home/visited";
import { dashboardAt } from "../links";
import {
  bool,
  type Check,
  type Checked,
  expectShape,
  list,
  num,
  oneOf,
  record,
  str,
} from "../orgs/shape";
import { createLoad } from "../profiler/async";
import { type Command, commandIndex } from "../ui/commands";
import { copy } from "../ui/Toast";
import { encode, int, text } from "../url";

const resourceKinds = [
  "machine",
  "session",
  "capture",
  "dashboard",
  "project",
  "organization",
] as const;
const telemetryKinds = ["service", "environment", "process", "symbol", "trace", "request"] as const;
const isKind = oneOf(...resourceKinds, ...telemetryKinds);
type Kind = Checked<typeof isKind>;
const telemetry = new Set<Kind>(telemetryKinds);
const optional =
  <T>(check: Check<T>): Check<T | undefined | null> =>
  (v): v is T | undefined | null =>
    v === undefined || v === null || check(v);
const hit = record({
  kind: isKind,
  id: str,
  name: str,
  org: num,
  org_name: str,
  personal: bool,
  detail: str,
  service: optional(str),
  environment: optional(str),
  machine: optional(num),
});
type Hit = Checked<typeof hit>;
const response = record({ results: list(hit) });

export interface Option extends Command {
  icon?: IconName;
  detail?: string;
  owner?: string;
  kind?: Kind | "live";
  identifier?: string;
}

interface Filters {
  q: string;
  kind?: Kind;
  org?: string;
  env?: string;
  tag?: string;
}

function kindOf(word: string) {
  const lower = word.toLowerCase();
  if (lower === "process" || lower === "processes") return "process";
  const key = lower.replace(/s$/u, "");
  if (key === "investigation") return "session";
  if (key === "host") return "machine";
  return isKind(key) ? key : undefined;
}

export function parseSearch(input: string): Filters {
  const filters: Filters = { q: "" };
  const words = [];
  for (const word of input.trim().split(/\s+/u)) {
    const colon = word.indexOf(":");
    const key = word.slice(0, colon).toLowerCase();
    const value = word.slice(colon + 1);
    if (colon > 0 && (key === "org" || key === "env" || key === "tag")) {
      filters[key] = value;
      continue;
    }
    const kind = colon > 0 && kindOf(key === "type" ? value : key);
    if (kind) {
      filters.kind = kind;
      if (key !== "type" && value) words.push(value);
    } else words.push(word);
  }
  filters.q = words.join(" ");
  return filters;
}

function destination(item: Hit) {
  const org = item.personal ? 0 : item.org;
  const kind = item.kind;
  switch (kind) {
    case "organization":
      return item.personal ? "/app/projects/personal/settings" : `/app/orgs/${item.id}`;
    case "machine":
    case "session":
    case "dashboard":
    case "capture":
    case "project":
      return visitHref({ ...item, kind, filter: null });
    case "symbol":
      return `/app/dashboards/live${encode({ org: int(0), fn: text() }, { org, fn: item.name })}`;
    case "trace":
    case "request":
      return `/app/dashboards/service-health${encode({ org: int(0), trace: text(), service: text(), environment: text() }, { org, trace: kind === "trace" ? item.name : "", service: item.service ?? "", environment: item.environment ?? "" })}`;
    default:
      return dashboardAt({
        org,
        service: item.service ?? (kind === "service" ? item.name : ""),
        environment: item.environment ?? (kind === "environment" ? item.name : ""),
        machine: item.machine ?? 0,
      });
  }
}

type Navigate = (href: string) => void;
function option(item: Hit, navigate: Navigate): Option {
  const kind = item.kind;
  const href = destination(item);
  const type = Object.hasOwn(visitTypes, kind)
    ? visitTypes[kind as keyof typeof visitTypes]
    : {
        label: kind.charAt(0).toUpperCase() + kind.slice(1),
        icon: kind === "organization" ? ("Projects" as const) : ("Live" as const),
      };
  return {
    id: `${kind}:${item.org}:${item.id}`,
    kind,
    identifier: item.id,
    title: item.name,
    detail: item.detail,
    owner: item.personal ? "Personal" : item.org_name,
    group: type.label,
    icon: type.icon,
    run: () => navigate(href),
  };
}

async function lookup(path: string, filters: Filters, signal: AbortSignal, navigate: Navigate) {
  const body = await getJson(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(filters),
    signal,
  });
  return expectShape(response, body, path).results.map((item) => option(item, navigate));
}

// Load the editor's WASM catalog only on demand. SQL text never goes to services.
async function catalogIndex() {
  const { readCatalog, sqlCatalog } = await import("../dashboards/validate");
  const { tables, functions, examples } = readCatalog(await sqlCatalog());
  const entries: Option[] = [];
  function entry(group: string, title: string, detail: string, value = title) {
    entries.push({
      id: `sql:${group}:${title}`,
      title,
      group,
      detail,
      keywords: detail,
      run: () => void copy(title, value),
    });
  }
  for (const table of tables)
    entry("Table", table.name, table.columns.map((c) => c.name).join(", "));
  for (const table of tables)
    for (const col of table.columns)
      entry("Field", `${table.name}.${col.name}`, `${col.type} · ${col.description}`, col.name);
  for (const fn of functions) entry("Function", fn.name, fn.signature);
  for (const example of examples) entry("Example", example.title, example.sql, example.sql);
  return commandIndex(entries);
}

/** Results live only for this opening. A slower source never blocks a faster one. */
export function useSearch(cloud: () => Navigate | undefined, input: () => string) {
  const [recent, setRecent] = createSignal<Option[]>([]);
  const [matches, setMatches] = createSignal<Option[]>([]);
  const [pending, setPending] = createSignal(0);
  const [failed, setFailed] = createSignal<string[]>([]);
  const filters = createMemo(() => parseSearch(input()));
  const sql = () => /^sql:/iu.test(input());
  const catalog = createLoad(() => (sql() ? "sql" : null), catalogIndex);
  createEffect(cloud, (navigate) => {
    setRecent([]);
    if (!navigate) return;
    let active = true;
    void fetchVisits().then(
      ({ visits }) => {
        if (!active) return;
        return setRecent(
          visits.map((visit) => {
            const href = visitHref(visit);
            const type = visitTypes[visit.kind];
            return {
              id: visit.kind === "live" ? href : `${visit.kind}:${visit.org}:${visit.id}`,
              kind: visit.kind,
              identifier: visit.id,
              group: type.label,
              title: visitName(visit),
              owner: visit.personal ? "Personal" : visit.org_name,
              icon: type.icon,
              run: () => navigate(href),
            };
          }),
        );
      },
      () => {
        /* History is optional, even offline. */
      },
    );
    return () => {
      active = false;
    };
  });
  createEffect(
    () => [cloud(), input(), filters(), sql()] as const,
    ([navigate, value, query, local]) => {
      setMatches([]);
      setFailed([]);
      setPending(0);
      if (!navigate || !value || local || /^[>?]/u.test(value)) return;
      if (query.tag !== undefined && !/^[^=,]+=[^,]+$/u.test(query.tag)) return;
      const paths: string[] = [];
      if (!query.kind || !telemetry.has(query.kind)) paths.push("/api/search");
      if (
        query.tag === undefined &&
        (!query.kind || telemetry.has(query.kind)) &&
        (query.q.length >= 2 || query.kind)
      )
        paths.push("/api/search/telemetry");
      const controller = new AbortController();
      const { signal } = controller;
      setPending(paths.length);
      const timer = setTimeout(() => {
        for (const path of paths) {
          void lookup(path, query, signal, navigate)
            .then(
              (rows) => {
                if (signal.aborted) return;
                return setMatches((prev) => [...prev, ...rows]);
              },
              () => {
                if (!signal.aborted)
                  setFailed((prev) => [
                    ...prev,
                    path.endsWith("telemetry") ? "Telemetry" : "Resources",
                  ]);
              },
            )
            .finally(() => {
              if (!signal.aborted) setPending((n) => n - 1);
            });
        }
      }, 85);
      return () => {
        clearTimeout(timer);
        controller.abort();
      };
    },
  );
  return {
    recent,
    matches,
    filters,
    sql,
    catalog,
    pending: () => (sql() ? catalog().kind === "loading" : pending() > 0),
    failed: () => (sql() ? (catalog().kind === "error" ? ["SQL catalog"] : []) : failed()),
  };
}
