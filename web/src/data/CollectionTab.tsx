import { createSignal, For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { FormError, Message } from "../auth/forms";
import { profilerAt, profilerSession } from "../links";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
import { EmptyState } from "../ui/States";
import {
  type Burst,
  createRule,
  type DataProject,
  deleteRule,
  fetchRecording,
  fetchServices,
  type Owner,
  type Policy,
  type Preset,
  PRESETS,
  type Recording,
  RULE_KINDS,
  type RuleKind,
  type RoutingRule,
  setPolicy,
  startBurst,
} from "./api";
import {
  bytes,
  ConfirmDialog,
  Input,
  ReadOnly,
  SavedBadge,
  useDataAction,
  useSavedFlash,
} from "./parts";
import { UnassignedInbox } from "./Unassigned";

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

const ANY = "";
const TIME = new Intl.DateTimeFormat(undefined, { timeStyle: "short" });

const presetOf = (raw: string): Preset =>
  (PRESETS as readonly string[]).includes(raw) ? (raw as Preset) : "prod";

function describe(rule: RoutingRule): string {
  if (rule.action === "exclude") {
    return "Never record";
  }
  if (rule.projectName === null) {
    return rule.serviceName === null
      ? "Record into agent's default project"
      : `Record as ${rule.serviceName} in agent's default project`;
  }
  return rule.serviceName === null
    ? `Record into ${rule.projectName}`
    : `Record into ${rule.projectName} as ${rule.serviceName}`;
}

function RuleList(props: { rules: RoutingRule[]; owner: boolean; onChanged: () => Promise<void> }) {
  const [deleting, setDeleting] = createSignal<RoutingRule | null>(null);
  const remove = useDataAction(props.onChanged, async (id: number) => {
    await deleteRule(id);
    setDeleting(null);
    await props.onChanged();
  });

  return (
    <>
      <Show
        when={props.rules.length > 0}
        fallback={<p class={styles.muted}>No rules. Agents record what they are told to.</p>}
      >
        <ul class={styles.list} aria-label="Routing rules">
          <For each={props.rules}>
            {(rule) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>
                    {KIND_LABEL[rule.kind]} matches <code>{rule.pattern}</code>
                  </span>
                  <span class={styles.muted}>{describe(rule)}</span>
                </span>
                <Show when={props.owner}>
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
    </>
  );
}

function RuleForm(props: { owner: Owner; projects: DataProject[]; onMade: () => Promise<void> }) {
  const [kind, setKind] = createSignal<RuleKind>("process");
  const [pattern, setPattern] = createSignal("");
  const [action, setAction] = createSignal<"record" | "exclude">("record");
  const [project, setProject] = createSignal(ANY);
  const [service, setService] = createSignal("");
  const targets = () => props.projects.filter((each) => !each.isUnassigned);
  const add = useDataAction(props.onMade, async () => {
    const record = action() === "record";
    await createRule(props.owner, {
      kind: kind(),
      pattern: pattern(),
      action: action(),
      projectId: record && project() !== ANY ? Number(project()) : null,
      serviceName: record && service().trim() !== "" ? service().trim() : null,
    });
    setPattern("");
    setService("");
    await props.onMade();
  });

  return (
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
          <Select
            label="Action"
            value={action()}
            options={[
              { value: "record", label: "Record it" },
              { value: "exclude", label: "Never record it" },
            ]}
            onChange={setAction}
          />
          <Show when={action() === "record"}>
            <Select
              label="Into project"
              value={project()}
              options={[
                { value: ANY, label: "Agent default" },
                ...targets().map((each) => ({ value: String(each.id), label: each.name })),
              ]}
              onChange={setProject}
            />
            <Input
              label="As service"
              value={service()}
              onInput={setService}
              placeholder="Optional"
            />
          </Show>
        </div>
      </div>
      <div class={styles.formActions}>
        <Button type="submit" variant="primary" aria-disabled={aria(add.busy())}>
          Add rule
        </Button>
      </div>
      <FormError error={add.error()} />
    </form>
  );
}

function Policies(props: { owner: Owner; data: Recording; onChanged: () => Promise<void> }) {
  const saved = useSavedFlash<string>();
  const change = useDataAction(props.onChanged, async (row: Policy, preset: Preset) => {
    saved.clear();
    await setPolicy(props.owner, {
      projectId: row.projectId,
      environment: row.environment,
      preset,
      machines: row.machines,
    });
    await props.onChanged();
    saved.flash(`${row.projectId}/${row.environment}`);
  });

  return (
    <Section title="Recording policy">
      <p class={styles.muted}>
        How much detail agents record for each project in each environment.{" "}
        {props.data.machines.length === 0
          ? "No machines are running yet, so nothing is recorded."
          : `About ${bytes(props.data.totalEstimatedBytesPerDay)} a day at these settings.`}
      </p>
      <For each={props.data.limitWarnings}>
        {(warning) => <Message tone="info">{warning}</Message>}
      </For>
      <Show
        when={props.data.policies.length > 0}
        fallback={<EmptyState title="No projects to record into" />}
      >
        <div class={styles.scroll}>
          <table class={styles.table} aria-label="Recording policy">
            <thead>
              <tr>
                <th scope="col">Project</th>
                <th scope="col">Environment</th>
                <th scope="col">Detail</th>
                <th scope="col">Per day</th>
              </tr>
            </thead>
            <tbody>
              <For
                each={props.data.policies}
                keyed={(each) => `${each.projectId}/${each.environment}`}
              >
                {(row) => {
                  const rowKey = () => `${row().projectId}/${row().environment}`;
                  return (
                    <tr>
                      <th scope="row">{row().projectName}</th>
                      <td>{row().environment}</td>
                      <td>
                        <span class={styles.cellInline}>
                          <Select
                            label={`Detail for ${row().projectName} in ${row().environment}`}
                            hideLabel
                            value={presetOf(row().preset)}
                            options={PRESETS.map((value) => ({
                              value,
                              label: PRESET_LABEL[value],
                            }))}
                            disabled={!props.data.isOwner || change.busy()}
                            onChange={(to) => void change.start(row(), to)}
                          />
                          <SavedBadge show={saved.saved() === rowKey()} />
                        </span>
                      </td>
                      <td>{bytes(row().estimatedBytesPerDay)}</td>
                    </tr>
                  );
                }}
              </For>
            </tbody>
          </table>
        </div>
      </Show>
      <Show when={!props.data.isOwner}>
        <ReadOnly>Only owners can change the recording policy.</ReadOnly>
      </Show>
      <FormError error={change.error()} />
    </Section>
  );
}

function BurstList(props: { bursts: Burst[] }) {
  return (
    <Show when={props.bursts.length > 0} fallback={<p class={styles.muted}>No bursts recently.</p>}>
      <ul class={styles.list} aria-label="Bursts">
        <For each={props.bursts}>
          {(each) => (
            <li class={styles.row}>
              <span class={styles.grow}>
                <span>
                  {each.projectName}: {each.preset} on {each.machineCount}{" "}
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
  );
}

function BurstForm(props: { owner: Owner; data: Recording; onStarted: () => Promise<void> }) {
  const projects = () => {
    const seen = new Map<number, string>();
    for (const row of props.data.policies) {
      if (row.canWrite) {
        seen.set(row.projectId, row.projectName);
      }
    }
    return [...seen];
  };
  const environments = () => [...new Set(props.data.policies.map((row) => row.environment))];
  const [picked, setPicked] = createSignal("");
  const project = () => {
    const ids = projects().map(([id]) => String(id));
    return ids.includes(picked()) ? picked() : (ids[0] ?? "");
  };
  const [environment, setEnvironment] = createSignal("");
  const [preset, setPreset] = createSignal<"dev" | "max">("dev");
  const [minutes, setMinutes] = createSignal("5");
  const start = useDataAction(props.onStarted, async () => {
    const duration = Math.round(Number(minutes()) * 60);
    if (!Number.isFinite(duration) || duration < 10 || duration > 3600) {
      throw new Error("A burst lasts between 1 and 60 minutes.");
    }
    await startBurst(props.owner, {
      projectId: Number(project()),
      environment: environment() === "" ? null : environment(),
      preset: preset(),
      durationSecs: duration,
    });
    await props.onStarted();
  });

  return (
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
          label="Project"
          value={project()}
          options={projects().map(([id, name]) => ({ value: String(id), label: name }))}
          onChange={setPicked}
        />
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
  );
}

/** Services, routing rules, unassigned inbox, recording policy, and bursts. */
export function CollectionTab(props: { owner: Owner }) {
  const load = useLoad(async () => {
    const [services, recording] = await Promise.all([
      fetchServices(props.owner),
      fetchRecording(props.owner),
    ]);
    return { services, recording };
  });

  return (
    <Loaded load={load} what="collection settings">
      {(data) => (
        <>
          <Show when={data().services.isOwner && data().services.unassigned.length > 0}>
            <Section title="Unassigned services">
              <UnassignedInbox
                owner={props.owner}
                programs={data().services.unassigned}
                projects={data().services.projects}
                onChanged={load.reload}
              />
            </Section>
          </Show>
          <Section title="Services">
            <Show
              when={data().services.services.length > 0}
              fallback={
                <EmptyState title="No services yet">
                  Services appear once an agent records a program into one of your projects.
                </EmptyState>
              }
            >
              <ul class={styles.list} aria-label="Services">
                <For each={data().services.services}>
                  {(each) => (
                    <li class={styles.row}>
                      <span class={styles.grow}>
                        <a
                          href={profilerAt({
                            filter: [{ key: "service", value: each.name }],
                            ...(props.owner === null ? {} : { org: props.owner }),
                          })}
                        >
                          {each.name}
                        </a>
                        <span class={styles.muted}>
                          {each.projectName}, {each.processesNow}{" "}
                          {each.processesNow === 1 ? "process" : "processes"} on {each.machines}{" "}
                          {each.machines === 1 ? "machine" : "machines"}
                        </span>
                      </span>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          </Section>
          <Section title="Routing rules">
            <p class={styles.muted}>
              Rules decide which programs agents record and where. Patterns use * and ?.
            </p>
            <RuleList
              rules={data().services.rules}
              owner={data().services.isOwner}
              onChanged={load.reload}
            />
            <Show
              when={data().services.isOwner}
              fallback={<ReadOnly>Only owners can change routing rules.</ReadOnly>}
            >
              <RuleForm
                owner={props.owner}
                projects={data().services.projects}
                onMade={load.reload}
              />
            </Show>
          </Section>
          <Policies owner={props.owner} data={data().recording} onChanged={load.reload} />
          <Section title="Bursts">
            <p class={styles.muted}>
              A burst records live machines in more detail for a few minutes, then goes back to the
              policy. It saves a session you can open later.
            </p>
            <Show when={data().recording.policies.length > 0}>
              <Show
                when={data().recording.policies.some((row) => row.canWrite)}
                fallback={<ReadOnly>Starting a burst needs write access to a project.</ReadOnly>}
              >
                <BurstForm owner={props.owner} data={data().recording} onStarted={load.reload} />
              </Show>
            </Show>
            <BurstList bursts={data().recording.bursts} />
          </Section>
        </>
      )}
    </Loaded>
  );
}
