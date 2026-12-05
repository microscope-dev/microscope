import { For, Show } from "solid-js";

import { FormError, formValues } from "../auth/forms";
import { Select } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { aria, uniqueId } from "../ui/focus";
import { EmptyState } from "../ui/States";
import {
  assignUnassigned,
  type DataProject,
  type Owner,
  stopUnassigned,
  type Unassigned,
} from "./api";
import { useDataAction } from "./parts";

import styles from "../orgs/orgs.module.css";

/**
 * Programs agents found that no rule puts in a project. Only owners see them, because until
 * they are assigned nobody has been granted access to them.
 */
export function UnassignedInbox(props: {
  owner: Owner;
  programs: Unassigned[];
  projects: DataProject[];
  onChanged: () => Promise<void>;
}) {
  const targets = () => props.projects.filter((each) => !each.isUnassigned);
  const assign = useDataAction(
    props.onChanged,
    async (program: Unassigned, projectId: number, service: string) => {
      await assignUnassigned(props.owner, program, projectId, service);
      await props.onChanged();
    },
  );
  const stop = useDataAction(props.onChanged, async (program: string) => {
    await stopUnassigned(props.owner, program);
    await props.onChanged();
  });
  return (
    <>
      <Show
        when={props.programs.length > 0}
        fallback={
          <EmptyState title="Nothing unassigned">
            Programs that agents see running but no rule places show up here.
          </EmptyState>
        }
      >
        <ul class={styles.list} aria-label="Unassigned programs">
          <For each={props.programs}>
            {(program) => {
              // Program names come from hosts, so they never go into an ID.
              const serviceId = uniqueId("service");
              return (
                <li class={styles.row}>
                  <span class={styles.grow}>
                    <code>{program.program}</code>
                    <span class={styles.muted}>
                      {program.processesNow} {program.processesNow === 1 ? "process" : "processes"}{" "}
                      on {program.machines} {program.machines === 1 ? "machine" : "machines"}
                    </span>
                  </span>
                  <Show
                    when={targets().length > 0}
                    fallback={<span class={styles.muted}>Make a project to assign it to.</span>}
                  >
                    <form
                      class={styles.actions}
                      onSubmit={(event) => {
                        const value = formValues(event);
                        void assign.start(program, Number(value("project")), value("service"));
                      }}
                    >
                      <Select
                        label={`Project for ${program.program}`}
                        name="project"
                        value={String(targets()[0]?.id ?? "")}
                        options={targets().map((each) => ({
                          value: String(each.id),
                          label: each.name,
                        }))}
                      />
                      <span class={styles.field}>
                        <label for={serviceId}>Service name</label>
                        <input
                          id={serviceId}
                          name="service"
                          class={styles.input}
                          value={program.program}
                          required
                          maxlength={64}
                        />
                      </span>
                      <Button type="submit" variant="primary" aria-disabled={aria(assign.busy())}>
                        Assign
                      </Button>
                    </form>
                  </Show>
                  <Button
                    variant="danger"
                    aria-label={`Stop recording ${program.program}`}
                    aria-disabled={aria(stop.busy())}
                    onClick={() => void stop.start(program.program)}
                  >
                    Stop recording
                  </Button>
                </li>
              );
            }}
          </For>
        </ul>
      </Show>
      <FormError error={assign.error() ?? stop.error()} />
    </>
  );
}
