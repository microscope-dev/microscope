import { createEffect, createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { FormError } from "../auth/forms";
import {
  createRule,
  fetchRecording,
  fetchServices,
  fetchSymbols,
  RULE_KINDS,
  type RuleKind,
} from "../data/api";
import { bytes, Input, useDataAction } from "../data/parts";
import { fetchCaptures } from "../home/api";
import { dashboardAt, capturePage } from "../links";
import { ago, fetchOverview } from "../machines/api";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
import { EmptyState } from "../ui/States";
import { useProject } from "./ProjectDetail";
import { ProjectSettings } from "./ProjectSettings";

import pageStyles from "../ui/page.module.css";
import styles from "./projects.module.css";

const KIND_LABEL: Record<RuleKind, string> = {
  process: "Process name",
  container: "Container name",
  image: "Container image",
  unit: "systemd unit",
};

function QuickRuleForm(props: { onAdded: () => Promise<void> }) {
  const ctx = useProject();
  const [kind, setKind] = createSignal<RuleKind>("process");
  const [pattern, setPattern] = createSignal("");
  const add = useDataAction(props.onAdded, async () => {
    await createRule(ctx.owner(), {
      kind: kind(),
      pattern: pattern(),
      action: "record",
      projectId: ctx.project().id,
      serviceName: null,
    });
    setPattern("");
    await props.onAdded();
  });

  return (
    <form
      class={pageStyles.formStack}
      onSubmit={(event) => {
        event.preventDefault();
        void add.start();
      }}
    >
      <div class={pageStyles.formGrid}>
        <Select
          label="Match on"
          value={kind()}
          options={RULE_KINDS.map((value) => ({ value, label: KIND_LABEL[value] }))}
          onChange={setKind}
        />
        <Input
          label="Pattern"
          value={pattern()}
          onInput={setPattern}
          required
          placeholder="api-*"
        />
      </div>
      <div class={pageStyles.formActions}>
        <Button type="submit" variant="primary" aria-disabled={aria(add.busy())}>
          Route into {ctx.project().name}
        </Button>
      </div>
      <FormError error={add.error()} />
    </form>
  );
}

/** /app/projects/:id — live overview or guided setup when no services are reporting yet. */
export function ProjectOverview() {
  const ctx = useProject();
  return (
    <div class={styles.overview}>
      <OverviewData />
      <Show when={ctx.project().permission === "admin" && ctx.project().id} keyed>
        {(id) => <ProjectSettings projectId={id} />}
      </Show>
    </div>
  );
}

function OverviewData() {
  const ctx = useProject();
  const load = useLoad(async () => {
    const owner = untrack(ctx.owner);
    const orgId = untrack(ctx.orgId);
    const project = untrack(ctx.project);
    const [services, recording, symbols, captures, fleet] = await Promise.all([
      fetchServices(owner),
      fetchRecording(owner),
      fetchSymbols(owner),
      fetchCaptures(orgId),
      fetchOverview(owner).catch(() => null),
    ]);
    return {
      isOwner: services.isOwner,
      services: services.services.filter((each) => each.projectName === project.name),
      rules: services.rules.filter((each) => each.projectId === project.id),
      policies: recording.policies.filter((each) => each.projectId === project.id),
      builds: symbols.builds.filter((each) => each.projectName === project.name),
      captures: captures.captures.filter((each) => each.projectName === project.name),
      liveMachines: fleet?.total.live ?? 0,
    };
  });

  createEffect(
    () => ctx.project().id,
    (_, prev) => {
      if (prev !== undefined) {
        void load.reload();
      }
    },
  );

  return (
    <Loaded load={load} what="project overview">
      {(data) => {
        const liveProcesses = () =>
          data().services.reduce((sum, each) => sum + each.processesNow, 0);
        const dailyBytes = () =>
          data().policies.reduce((sum, each) => sum + each.estimatedBytesPerDay, 0);
        const missingBuilds = () =>
          data().builds.filter((each) => each.status === "missing").length;
        const ownerQuery = () => (ctx.orgId() === 0 ? "" : `?org=${ctx.orgId()}`);

        return (
          <>
            <Show when={data().services.length === 0}>
              <Section title={`Set up ${ctx.project().name}`}>
                <ol class={styles.steps}>
                  <li class={styles.step}>
                    <div class={styles.stepHeader}>
                      <span class={styles.stepTitle}>1. Connect a machine</span>
                      <span
                        class={[
                          styles.badge,
                          data().liveMachines > 0 ? styles.badgeOk : styles.badgeMuted,
                        ].join(" ")}
                      >
                        {data().liveMachines > 0
                          ? `${data().liveMachines} online`
                          : "No agents online"}
                      </span>
                    </div>
                    <p class={pageStyles.muted}>
                      {data().liveMachines > 0
                        ? "You already have an agent reporting in this workspace."
                        : "Install the Microscope agent on a host so it can discover and profile your services."}{" "}
                      <a href={`/app/machines/add${ownerQuery()}`}>Add a machine</a>
                    </p>
                  </li>
                  <li class={styles.step}>
                    <div class={styles.stepHeader}>
                      <span class={styles.stepTitle}>
                        2. Route a service into {ctx.project().name}
                      </span>
                      <Show when={data().rules.length > 0}>
                        <span class={[styles.badge, styles.badgeOk].join(" ")}>
                          {data().rules.length} {data().rules.length === 1 ? "rule" : "rules"}
                        </span>
                      </Show>
                    </div>
                    <p class={pageStyles.muted}>
                      Tell agents which processes, containers, or systemd units belong to this
                      project.
                    </p>
                    <Show when={data().isOwner}>
                      <QuickRuleForm onAdded={load.reload} />
                    </Show>
                  </li>
                  <li class={styles.step}>
                    <div class={styles.stepHeader}>
                      <span class={styles.stepTitle}>3. Debug symbols (optional)</span>
                    </div>
                    <p class={pageStyles.muted}>
                      For stripped production binaries, mint a CI upload token under{" "}
                      <a href={`/app/projects/${ctx.project().id}/symbols`}>Symbols</a>.
                    </p>
                  </li>
                </ol>
              </Section>
            </Show>

            <Show when={data().services.length > 0}>
              <div class={styles.statGrid}>
                <div class={styles.stat}>
                  <span class={styles.statLabel}>Services</span>
                  <span class={styles.statValue}>{data().services.length}</span>
                </div>
                <div class={styles.stat}>
                  <span class={styles.statLabel}>Live processes</span>
                  <span class={styles.statValue}>{liveProcesses()}</span>
                </div>
                <div class={styles.stat}>
                  <span class={styles.statLabel}>Est. daily data</span>
                  <span class={styles.statValue}>{bytes(dailyBytes())}</span>
                </div>
                <div class={styles.stat}>
                  <span class={styles.statLabel}>Symbols</span>
                  <span class={styles.statValue}>
                    {data().builds.length === 0
                      ? "—"
                      : missingBuilds() === 0
                        ? "All OK"
                        : `${missingBuilds()} missing`}
                  </span>
                </div>
              </div>

              <Section title="Services">
                <ul class={pageStyles.list} aria-label="Project services">
                  <For each={data().services}>
                    {(svc) => (
                      <li class={pageStyles.row}>
                        <span class={pageStyles.grow}>
                          <a
                            href={dashboardAt({
                              org: ctx.orgId(),
                              project: ctx.project().id,
                              service: svc.name,
                            })}
                          >
                            {svc.name}
                          </a>
                          <span class={pageStyles.muted}>
                            {svc.processesNow} {svc.processesNow === 1 ? "process" : "processes"} on{" "}
                            {svc.machines} {svc.machines === 1 ? "machine" : "machines"}
                          </span>
                        </span>
                      </li>
                    )}
                  </For>
                </ul>
              </Section>
            </Show>

            <Section title="Recent captures">
              <Show
                when={data().captures.length > 0}
                fallback={
                  <EmptyState title="No uploaded captures">
                    Upload one with <code>microscope upload trace.usprof</code>.
                  </EmptyState>
                }
              >
                <ul class={pageStyles.list} aria-label="Project captures">
                  <For each={data().captures.slice(0, 8)}>
                    {(cap) => (
                      <li class={pageStyles.row}>
                        <span class={pageStyles.grow}>
                          <a href={capturePage(cap.id, ctx.orgId())}>{cap.name}</a>
                          <span class={pageStyles.muted}>{ago(cap.createdAt, Date.now())}</span>
                        </span>
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            </Section>
          </>
        );
      }}
    </Loaded>
  );
}
