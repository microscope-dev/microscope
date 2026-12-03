import { createSignal, For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { FormError, Message } from "../auth/forms";
import { profilerSession } from "../links";
import { Section, Select } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
import {
  type Burst,
  fetchRecording,
  type Owner,
  type Policy,
  type Preset,
  PRESETS,
  type Recording,
  setPolicy,
  startBurst,
} from "./api";
import { bytes, Input, ReadOnly, useDataAction } from "./parts";

import styles from "../orgs/orgs.module.css";

const PRESET_LABEL: Record<Preset, string> = {
  prod: "Production (light)",
  dev: "Development (detailed)",
  max: "Maximum",
};

const presetOf = (raw: string): Preset =>
  (PRESETS as readonly string[]).includes(raw) ? (raw as Preset) : "prod";

function Policies(props: { owner: Owner; data: Recording; onChanged: () => Promise<void> }) {
  const change = useDataAction(props.onChanged, async (row: Policy, preset: Preset) => {
    // services sets every column it is sent, so the machine cap goes along unchanged.
    await setPolicy(props.owner, {
      projectId: row.projectId,
      environment: row.environment,
      preset,
      machines: row.machines,
    });
    await props.onChanged();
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
              {/* Keyed, so a reload keeps each row and the focus in it. */}
              <For
                each={props.data.policies}
                keyed={(each) => `${each.projectId}/${each.environment}`}
              >
                {(row) => (
                  <tr>
                    <th scope="row">{row().projectName}</th>
                    <td>{row().environment}</td>
                    <td>
                      <Select
                        label={`Detail for ${row().projectName} in ${row().environment}`}
                        hideLabel
                        value={presetOf(row().preset)}
                        options={PRESETS.map((value) => ({ value, label: PRESET_LABEL[value] }))}
                        disabled={!props.data.isOwner || change.busy()}
                        onChange={(to) => void change.start(row(), to)}
                      />
                    </td>
                    <td>{bytes(row().estimatedBytesPerDay)}</td>
                  </tr>
                )}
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

const TIME = new Intl.DateTimeFormat(undefined, { timeStyle: "short" });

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
  // The first project until one is picked, and again if a reload takes the picked one away.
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
      class={styles.inline}
      onSubmit={(event) => {
        event.preventDefault();
        void start.start();
      }}
    >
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
      <Button type="submit" variant="primary" aria-disabled={aria(start.busy())}>
        Start burst
      </Button>
      <FormError error={start.error()} />
    </form>
  );
}

/** The recording policy per project and environment, and short high-detail bursts. */
export function RecordingTab(props: { owner: Owner }) {
  const load = useLoad(() => fetchRecording(props.owner));
  return (
    <Loaded load={load} what="the recording policy">
      {(data) => (
        <>
          <Policies owner={props.owner} data={data()} onChanged={load.reload} />
          <Section title="Bursts">
            <p class={styles.muted}>
              A burst records live machines in more detail for a few minutes, then goes back to the
              policy. It saves a session you can open later.
            </p>
            <Show when={data().policies.length > 0}>
              <Show
                when={data().policies.some((row) => row.canWrite)}
                fallback={<ReadOnly>Starting a burst needs write access to a project.</ReadOnly>}
              >
                <BurstForm owner={props.owner} data={data()} onStarted={load.reload} />
              </Show>
            </Show>
            <BurstList bursts={data().bursts} />
          </Section>
        </>
      )}
    </Loaded>
  );
}
