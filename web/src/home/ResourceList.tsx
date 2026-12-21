import type { JSX } from "@solidjs/web";
import { createMemo, For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { bytes } from "../data/parts";
import {
  dashboardHref,
  fetchDashboards,
  fetchSessions,
  type Session,
  sessionName,
} from "../fleet/saved";
import { capturePage, sessionPage } from "../links";
import { ago } from "../machines/api";
import { fetchProjects, PERMISSION_LABEL } from "../orgs/api";
import { fetchCaptures, fetchVisits, type Owner } from "./api";
import type { Section } from "./sections";
import { type IconName, SymbolIcon } from "./SymbolIcon";
import { visitHref, visitName, visitTypes } from "./visited";

import styles from "./home.module.css";

interface Row {
  name: string;
  href: string;
  owner: string;
  detail: string;
  icon?: IconName;
  time: number | null;
  note?: string;
}

const columns = {
  Recent: [null, "Opened", ""],
  Projects: [
    "Access",
    null,
    "No projects here yet. Projects group services and their recording policies, routing rules and debug symbols.",
  ],
  Dashboards: [
    "Access",
    "Updated",
    "No saved dashboards yet. Start with a template or create a dashboard.",
  ],
  Investigations: [
    "Retention",
    "Opened",
    "No investigations yet. Save an investigation from a dashboard to revisit the same time window.",
  ],
  Captures: [
    "Size",
    "Uploaded",
    "No uploaded captures. Upload one with microscope upload trace.usprof.",
  ],
} as const;
type List = keyof typeof columns;

function retention(item: Session) {
  if (item.pinStatus === "pinned") return `Pinned · ${bytes(item.pinnedBytes)}`;
  if (item.pinStatus === "cap_exceeded") return "Pin limit reached";
  if (item.expiresAt === null) return "Kept";
  return `Expires ${new Date(item.expiresAt * 1000).toLocaleDateString()}`;
}

async function ownedRows(
  section: Exclude<List, "Recent" | "Projects">,
  owner: Owner,
): Promise<Row[]> {
  const org = owner.org ?? 0;
  switch (section) {
    case "Dashboards":
      return (await fetchDashboards(org)).dashboards
        .filter((item) => !item.builtin)
        .map((item) => ({
          name: item.name,
          href: dashboardHref(item, org),
          owner: owner.name,
          time: item.updatedAt,
          detail: item.locked ? "Locked" : item.canEdit ? "Can edit" : "View only",
          note: item.ownerUsername ? `By ${item.ownerUsername}` : "",
        }));
    case "Captures":
      return (await fetchCaptures(org)).captures.map((item) => ({
        name: item.name,
        href: capturePage(item.id, org),
        owner: owner.name,
        time: item.createdAt,
        detail: bytes(item.byteLen),
        note: [item.projectName, item.uploadedBy].filter(Boolean).join(" · "),
      }));
    case "Investigations":
      return (await fetchSessions(org)).sessions.map((item) => ({
        name: sessionName(item),
        href: sessionPage(item.id),
        owner: owner.name,
        time: item.lastOpenedAt,
        detail: retention(item),
        note: [
          item.ownerUsername,
          item.captureId ? "Capture" : item.layout.title,
          item.locked ? "Locked" : "",
        ]
          .filter(Boolean)
          .join(" · "),
      }));
  }
}

async function rows(section: List, owners: readonly Owner[]): Promise<Row[]> {
  const ids = new Set(owners.map((each) => each.org));
  if (section === "Projects") {
    return (await fetchProjects())
      .filter((item) => !item.is_unassigned && ids.has(item.org?.id ?? null))
      .map((item) => ({
        name: item.name,
        href: `/app/projects/${item.id}`,
        owner: item.org?.name ?? "Personal",
        detail: PERMISSION_LABEL[item.permission],
        time: null,
      }));
  }
  if (section === "Recent") {
    return (await fetchVisits()).visits
      .filter((item) => ids.has(item.personal ? null : item.org))
      .map((item) => ({
        name: visitName(item),
        href: visitHref(item),
        detail: visitTypes[item.kind].label,
        icon: visitTypes[item.kind].icon,
        owner: item.personal ? "Personal" : item.org_name,
        time: item.visited_at,
      }));
  }
  const lists = await Promise.all(owners.map((owner) => ownedRows(section, owner)));
  return lists.flat().toSorted((a, b) => (b.time ?? 0) - (a.time ?? 0));
}

export function ResourceList(props: {
  section: Exclude<Section, "Visualizers">;
  owners: readonly Owner[];
  search: string;
  children: JSX.Element;
}) {
  return (
    <Show when={props.section !== "Machines" && props.section} keyed>
      {(section) => {
        const load = useLoad(() => rows(section, props.owners));
        const [detail, time, empty] = columns[section];
        return (
          <Loaded load={load} what={section.toLowerCase()}>
            {(items) => {
              const matches = createMemo(() => {
                const q = props.search.trim().toLowerCase();
                return items().filter((item) =>
                  [item.name, item.detail, item.note, item.owner].some((value) =>
                    value?.toLowerCase().includes(q),
                  ),
                );
              });
              return (
                <Show
                  when={matches().length}
                  fallback={
                    props.search.trim() ? (
                      <div class={styles.empty}>No matches. Try a shorter search.</div>
                    ) : section === "Recent" ? (
                      props.children
                    ) : (
                      <div class={styles.empty}>{empty}</div>
                    )
                  }
                >
                  <div class={[styles.table, (!detail || !time) && styles.threeColumns]}>
                    <div class={styles.labels} aria-hidden="true">
                      <span>Name</span>
                      <Show when={detail}>
                        <span>{detail}</span>
                      </Show>
                      <span>Organization</span>
                      <Show when={time}>
                        <span>{time}</span>
                      </Show>
                    </div>
                    <ul aria-label={section === "Captures" ? "Uploaded captures" : section}>
                      <For each={matches()}>
                        {(item) => (
                          <li>
                            <a class={styles.row} href={item.href} title={item.icon && item.detail}>
                              <span>
                                <Show when={item.icon}>
                                  {(icon) => <SymbolIcon name={icon()} />}
                                </Show>
                                <strong>{item.name}</strong>
                                <Show when={item.note}>
                                  <small>{item.note}</small>
                                </Show>
                              </span>
                              <Show when={detail}>
                                <span>{item.detail}</span>
                              </Show>
                              <span>{item.owner}</span>
                              <Show when={time}>
                                <span>{item.time === null ? "" : ago(item.time, Date.now())}</span>
                              </Show>
                            </a>
                          </li>
                        )}
                      </For>
                    </ul>
                  </div>
                </Show>
              );
            }}
          </Loaded>
        );
      }}
    </Show>
  );
}
