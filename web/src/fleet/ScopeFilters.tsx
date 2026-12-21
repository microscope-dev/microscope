import { createMemo, createSignal, For, Show } from "solid-js";

import { getJson } from "../api";
import type { Scope } from "../dashboards/sql";
import type { Project } from "../orgs/api";
import { createLoad } from "../profiler/async";
import { aria } from "../ui/focus";
import { Popover } from "../ui/Popover";
import { fleetBody } from "./body";
import { answerOf, QUERY_PATH } from "./model";

import styles from "./ScopeFilters.module.css";

type Option = { value: string; label: string };

function Filter(props: {
  label: string;
  value: string;
  options: Option[];
  status?: "loading" | "ready" | "error";
  free?: boolean;
  change: (value: string) => void;
}) {
  const [search, setSearch] = createSignal("");
  const selected = () => props.options.find((item) => item.value === props.value)?.label;
  const display = () => selected() ?? (props.value || "All");
  const plus = () => props.label === "Machine" && !props.value;
  const matches = createMemo(() => {
    const query = search().trim();
    const options = [{ value: "", label: "All" }, ...props.options];
    if (props.value && !selected()) options.push({ value: props.value, label: props.value });
    const found = options.filter((item) => item.label.toLowerCase().includes(query.toLowerCase()));
    if (props.free && query && !found.some((item) => item.value === query)) {
      found.push({ value: query, label: `Use “${query}”` });
    }
    return found;
  });
  const choose = (element: HTMLElement, option: Option) => {
    element.closest<HTMLElement>("[popover]")?.hidePopover();
    if (option.value !== props.value) props.change(option.value);
  };
  return (
    <Popover
      title={`Filter by ${props.label.toLowerCase()}`}
      ariaLabel={plus() ? "Filter by machine" : `${props.label} ${display()}`}
      triggerClass={
        styles[plus() ? "plus" : props.value && props.label !== "Project" ? "active" : "trigger"] ??
        ""
      }
      label={
        <Show when={!plus()} fallback={<span title="Filter by machine">+</span>}>
          <span class={styles.label}>{props.label}</span>{" "}
          <span class={styles.value}>{display()}</span>
          <svg width="15" height="15" viewBox="0 0 24 24" aria-hidden="true">
            <path d="m6 9 6 6 6-6" stroke="currentColor" stroke-width="2" fill="none" />
          </svg>
        </Show>
      }
    >
      <div class={styles.menu}>
        <input
          aria-label={`Find ${props.label}`}
          placeholder={`Find ${props.label.toLowerCase()}…`}
          autocomplete="off"
          value={search()}
          onFocus={(event) => {
            const from = event.relatedTarget;
            if (from instanceof Node && event.currentTarget.parentElement?.contains(from)) return;
            setSearch("");
          }}
          onInput={(event) => setSearch(event.currentTarget.value)}
          onKeyDown={(event) => {
            if (event.key !== "Enter" || event.isComposing) return;
            event.preventDefault();
            const typed = search().trim();
            const first = matches().find((item) => item.value === typed) ?? matches()[0];
            if (first) choose(event.currentTarget, first);
          }}
        />
        <div class={styles.options}>
          <For each={matches()}>
            {(item) => (
              <button
                type="button"
                aria-pressed={aria(item.value === props.value)}
                onClick={(event) => choose(event.currentTarget, item)}
              >
                <span aria-hidden="true">{item.value === props.value ? "✓" : ""}</span>
                {item.label}
              </button>
            )}
          </For>
          <Show when={props.status === "loading"}>Loading…</Show>
          <Show when={props.status === "error"}>Suggestions unavailable.</Show>
          <Show when={matches().length === 0 && (!props.status || props.status === "ready")}>
            No matches
          </Show>
        </div>
      </div>
    </Popover>
  );
}

export function ScopeFilters(props: {
  scope: Scope;
  projects: Project[];
  fixed: boolean;
  owner: number;
  change: (scope: Scope) => void;
}) {
  const dimensions = createLoad(
    () => {
      const { project, fromNs, toNs, seconds } = props.scope;
      return { owner: props.owner, project, fromNs, toNs, seconds };
    },
    async ({ owner, project, fromNs, toNs, seconds }, signal) => {
      const scope = {
        org_id: owner || undefined,
        project_ids: project === undefined ? [] : [project],
        time_range:
          fromNs && toNs
            ? { kind: "absolute", start_time: BigInt(fromNs), end_time: BigInt(toNs) }
            : { kind: "relative", duration_secs: seconds ?? 3600 },
      };
      const result = await getJson(QUERY_PATH.dimensions, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: fleetBody({ scope }),
        signal,
      });
      return answerOf("dimensions", result);
    },
  );
  const data = () => {
    const state = dimensions();
    return state.kind === "ready" ? state.value : null;
  };
  const projects = createMemo(() =>
    props.projects
      .filter((project) => (project.org?.id ?? 0) === props.owner && project.permission !== "none")
      .map((project) => ({ value: String(project.id), label: project.name })),
  );
  const project = () => String(props.scope.project ?? "");
  const change = (key: "project" | "service" | "environment" | "machine", value: string) => {
    const next = { ...props.scope };
    if (key === "project") {
      delete next.service;
      delete next.environment;
      delete next.machine;
    }
    if (!value) delete next[key];
    else if (key === "machine" || key === "project") next[key] = Number(value);
    else next[key] = value;
    props.change(next);
  };
  return (
    <>
      <Show
        when={props.fixed}
        fallback={
          <Filter
            label="Project"
            value={project()}
            options={projects()}
            change={(v) => change("project", v)}
          />
        }
      >
        <button type="button" class={styles.fixed} disabled>
          <span class={styles.label}>Project</span>
          <span class={styles.value}>
            {projects().find((item) => item.value === project())?.label ?? (project() || "All")}
          </span>
        </button>
      </Show>
      <For
        each={
          [
            { label: "Service", key: "service", dimension: "service.name" },
            { label: "Environment", key: "environment", dimension: "deployment.environment" },
          ] as const
        }
      >
        {(field) => (
          <Filter
            label={field.label}
            value={props.scope[field.key] ?? ""}
            options={(data()?.indexed[field.dimension] ?? []).map((value) => ({
              value,
              label: value,
            }))}
            status={dimensions().kind}
            free
            change={(value) => change(field.key, value)}
          />
        )}
      </For>
      <Filter
        label="Machine"
        value={String(props.scope.machine ?? "")}
        options={(data()?.machines ?? []).map(({ id, hostname }) => ({
          value: String(id),
          label: `${hostname} #${id}`,
        }))}
        status={dimensions().kind}
        change={(v) => change("machine", v)}
      />
    </>
  );
}
