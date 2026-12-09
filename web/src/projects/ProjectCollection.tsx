import { createEffect, createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { FormError, Message } from "../auth/forms";
import {
  type Burst,
  createRule,
  deleteRule,
  fetchRecording,
  fetchServices,
  type Policy,
  type Preset,
  PRESETS,
  RULE_KINDS,
  type RuleKind,
  type RoutingRule,
  setPolicy,
  startBurst,
} from "../data/api";
import {
  bytes,
  ConfirmDialog,
  Input,
  ReadOnly,
  SavedBadge,
  useDataAction,
  useSavedFlash,
} from "../data/parts";
import { profilerSession } from "../links";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
import { EmptyState } from "../ui/States";
import { useProject } from "./ProjectDetail";

import styles from "../ui/page.module.css";

const KIND_LABEL: Record<RuleKind, string> = {
  process: "Process name",
  container: "Container name",
  image: "Container image",
  unit: "systemd unit",
};

const PRESET_LABEL: Record<Preset, string> = {
  prod: "Production (light)",
  dev: "Development (detailed)",
  max: "Maximum",
};

const TIME = new Intl.DateTimeFormat(undefined, { timeStyle: "short" });
const presetOf = (raw: string): Preset =>
  (PRESETS as readonly string[]).includes(raw) ? (raw as Preset) : "prod";

function ProjectRules(props: {
  rules: RoutingRule[];
  isOwner: boolean;
  onChanged: () => Promise<void>;
}) {
  const ctx = useProject();
  const [deleting, setDeleting] = createSignal<RoutingRule | null>(null);
  const [kind, setKind] = createSignal<RuleKind>("process");
  const [pattern, setPattern] = createSignal("");
  const [service, setService] = createSignal("");

  const add = useDataAction(props.onChanged, async () => {
    await createRule(ctx.owner(), {
      kind: kind(),
      pattern: pattern(),
      action: "record",
      projectId: ctx.project().id,
      serviceName: service().trim() === "" ? null : service().trim(),
    });
    setPattern("");
    setService("");
    await props.onChanged();
  });

  const remove = useDataAction(props.onChanged, async (id: number) => {
    await deleteRule(id);
    setDeleting(null);
    await props.onChanged();
  });

  return (
    <Section title="Routing rules">
      <p class={styles.muted}>
        Match programs on your machines to route them into <strong>{ctx.project().name}</strong>.
        Patterns use * and ?.
      </p>
      <Show
        when={props.rules.length > 0}
        fallback={<p class={styles.muted}>No routing rules for this project yet.</p>}
      >
        <ul class={styles.list} aria-label="Routing rules">
          <For each={props.rules}>
            {(rule) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>
                    {KIND_LABEL[rule.kind]} matches <code>{rule.pattern}</code>
                  </span>
                  <span class={styles.muted}>
                    {rule.serviceName === null
                      ? `Record into ${ctx.project().name}`
                      : `Record into ${ctx.project().name} as ${rule.serviceName}`}
                  </span>
                </span>
                <Show when={props.isOwner}>
                  <Button
                    variant="danger"
                    aria-label={`Delete rule ${rule.pattern}`}
                    onClick={() => setDeleting(rule)}
                  >
                    Delete
                  </Button>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show
        when={props.isOwner}
        fallback={<ReadOnly>Only owners can change routing rules.</ReadOnly>}
      >
        <form
          class={styles.subpanel}
          onSubmit={(event) => {
            event.preventDefault();
            void add.start();
          }}
        >
          <h3 class={styles.subpanelTitle}>Add a rule</h3>
          <div class={styles.clause}>
            <span class={styles.clauseLabel}>When</span>
            <div class={styles.formGrid}>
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
          </div>
          <div class={styles.clause}>
            <span class={styles.clauseLabel}>Then</span>
            <div class={styles.formGrid}>
              <Input
                label="As service"
                value={service()}
                onInput={setService}
                placeholder="Optional (uses program name)"
              />
            </div>
          </div>
          <div class={styles.formActions}>
            <Button type="submit" variant="primary" aria-disabled={aria(add.busy())}>
              Add rule
            </Button>
          </div>
          <FormError error={add.error()} />
        </form>
      </Show>
      <ConfirmDialog
        open={deleting() !== null}
        title="Delete routing rule?"
        body={(() => {
          const target = deleting();
          return target
            ? `Agents will stop matching ${KIND_LABEL[target.kind].toLowerCase()} "${target.pattern}".`
            : undefined;
        })()}
        confirmLabel="Delete"
        busy={remove.busy()}
        error={remove.error()}
        onConfirm={() => {
          const target = deleting();
          if (target) {
            void remove.start(target.id);
          }
        }}
        onClose={() => setDeleting(null)}
      />
    </Section>
  );
}

function ProjectPolicies(props: {
  policies: Policy[];
  warnings: string[];
  isOwner: boolean;
  onChanged: () => Promise<void>;
}) {
  const ctx = useProject();
  const saved = useSavedFlash<string>();
  const change = useDataAction(props.onChanged, async (row: Policy, preset: Preset) => {
    saved.clear();
    await setPolicy(ctx.owner(), {
      projectId: row.projectId,
      environment: row.environment,
      preset,
      machines: row.machines,
    });
    await props.onChanged();
    saved.flash(row.environment);
  });

  return (
    <Section title="Recording policy">
      <p class={styles.muted}>
        How much detail agents record in each environment for this project.
      </p>
      <For each={props.warnings}>{(warning) => <Message tone="info">{warning}</Message>}</For>
      <Show
        when={props.policies.length > 0}
        fallback={<EmptyState title="No environments reporting yet" />}
      >
        <div class={styles.scroll}>
          <table class={styles.table} aria-label="Recording policy">
            <thead>
              <tr>
                <th scope="col">Environment</th>
                <th scope="col">Detail</th>
                <th scope="col">Per day</th>
              </tr>
            </thead>
            <tbody>
              <For each={props.policies} keyed={(each) => each.environment}>
                {(row) => (
                  <tr>
                    <th scope="row">{row().environment}</th>
                    <td>
                      <span class={styles.cellInline}>
                        <Select
                          label={`Detail in ${row().environment}`}
                          hideLabel
                          value={presetOf(row().preset)}
                          options={PRESETS.map((value) => ({
                            value,
                            label: PRESET_LABEL[value],
                          }))}
                          disabled={!props.isOwner || change.busy()}
                          onChange={(to) => void change.start(row(), to)}
                        />
                        <SavedBadge show={saved.saved() === row().environment} />
                      </span>
                    </td>
                    <td>{bytes(row().estimatedBytesPerDay)}</td>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </div>
      </Show>
      <Show when={!props.isOwner}>
        <ReadOnly>Only owners can change the recording policy.</ReadOnly>
      </Show>
      <FormError error={change.error()} />
    </Section>
  );
}

function ProjectBursts(props: {
  policies: Policy[];
  bursts: Burst[];
  onStarted: () => Promise<void>;
}) {
  const ctx = useProject();
  const environments = () => [...new Set(props.policies.map((row) => row.environment))];
  const canWrite = () => props.policies.some((row) => row.canWrite);
  const [environment, setEnvironment] = createSignal("");
  const [preset, setPreset] = createSignal<"dev" | "max">("dev");
  const [minutes, setMinutes] = createSignal("5");

  const start = useDataAction(props.onStarted, async () => {
    const duration = Math.round(Number(minutes()) * 60);
    if (!Number.isFinite(duration) || duration < 10 || duration > 3600) {
      throw new Error("A burst lasts between 1 and 60 minutes.");
    }
    await startBurst(ctx.owner(), {
      projectId: ctx.project().id,
      environment: environment() === "" ? null : environment(),
      preset: preset(),
      durationSecs: duration,
    });
    await props.onStarted();
  });

  return (
    <Section title="Bursts">
      <p class={styles.muted}>
        Record machines running <strong>{ctx.project().name}</strong> in higher detail for a few
        minutes, then return to the policy.
      </p>
      <Show when={props.policies.length > 0}>
        <Show
          when={canWrite()}
          fallback={<ReadOnly>Starting a burst needs write access to this project.</ReadOnly>}
        >
          <form
            novalidate
            class={styles.formStack}
            onSubmit={(event) => {
              event.preventDefault();
              void start.start();
            }}
          >
            <div class={styles.formGrid}>
              <Select
                label="Environment"
                value={environment()}
                options={[
                  { value: "", label: "Every environment" },
                  ...environments().map((value) => ({ value, label: value })),
                ]}
                onChange={setEnvironment}
              />
              <Select
                label="Detail"
                value={preset()}
                options={[
                  { value: "dev", label: PRESET_LABEL.dev },
                  { value: "max", label: PRESET_LABEL.max },
                ]}
                onChange={setPreset}
              />
              <Input
                label="Minutes"
                type="number"
                min={1}
                max={60}
                value={minutes()}
                onInput={setMinutes}
              />
            </div>
            <div class={styles.formActions}>
              <Button type="submit" variant="primary" aria-disabled={aria(start.busy())}>
                Start burst
              </Button>
            </div>
            <FormError error={start.error()} />
          </form>
        </Show>
      </Show>
      <Show
        when={props.bursts.length > 0}
        fallback={<p class={styles.muted}>No recent bursts for this project.</p>}
      >
        <ul class={styles.list} aria-label="Bursts">
          <For each={props.bursts}>
            {(each) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>
                    {each.preset} on {each.machineCount}{" "}
                    {each.machineCount === 1 ? "machine" : "machines"}
                  </span>
                  <span class={styles.muted}>
                    {each.active ? "Running until" : "Ended"}{" "}
                    {TIME.format(new Date(each.endsAt * 1000))}
                  </span>
                </span>
                <Show when={each.sessionId}>
                  {(id) => <a href={profilerSession(id())}>Open session</a>}
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </Section>
  );
}

/** /app/projects/:id/collection — recording policy, bursts, and routing rules for this project. */
export function ProjectCollection() {
  const ctx = useProject();
  const load = useLoad(async () => {
    const owner = untrack(ctx.owner);
    const project = untrack(ctx.project);
    const [services, recording] = await Promise.all([fetchServices(owner), fetchRecording(owner)]);
    return {
      isOwner: services.isOwner,
      rules: services.rules.filter((each) => each.projectId === project.id),
      policies: recording.policies.filter((each) => each.projectId === project.id),
      bursts: recording.bursts.filter((each) => each.projectName === project.name),
      warnings: recording.limitWarnings,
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
    <Loaded load={load} what="collection settings">
      {(data) => (
        <>
          <ProjectPolicies
            policies={data().policies}
            warnings={data().warnings}
            isOwner={data().isOwner}
            onChanged={load.reload}
          />
          <ProjectBursts
            policies={data().policies}
            bursts={data().bursts}
            onStarted={load.reload}
          />
          <ProjectRules rules={data().rules} isOwner={data().isOwner} onChanged={load.reload} />
        </>
      )}
    </Loaded>
  );
}
