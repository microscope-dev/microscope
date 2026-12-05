import { useNavigate } from "@solidjs/router";
import { createMemo, createSignal, For, Match, Show, Switch } from "solid-js";

import { errorMessage } from "../auth/errors";
import { FormError, formValues, useAction } from "../auth/forms";
import { fetchOrgs, fetchProjects } from "../orgs/api";
import { createLoad, shown } from "../profiler/async";
import { Button } from "../ui/Button";
import { type ReadyMachine, startRemote } from "./remote";

import styles from "./RemoteStart.module.css";

/**
 * Attaches to a process on one of `machines` for a project the person may write to, then opens
 * the session. With one machine there is nothing to pick.
 */
export function RemoteStartForm(props: { machines: readonly ReadyMachine[] }) {
  const navigate = useNavigate();
  const [picked, setPicked] = createSignal<number | null>(null);
  const machine = () =>
    props.machines.find((each) => each.id === picked()) ?? props.machines[0] ?? null;
  const projects = createLoad(
    () => machine()?.org_id ?? null,
    async (org) => {
      const [allProjects, orgs] = await Promise.all([fetchProjects(), fetchOrgs()]);
      // Personal projects carry org: null, while a machine in the personal org carries its org_id,
      // which is absent from /api/orgs.
      const isNamedOrg = orgs.some((each) => each.id === org);
      return allProjects.filter(
        (each) =>
          (isNamedOrg ? each.org?.id === org : each.org === null) &&
          (each.permission === "write" || each.permission === "admin"),
      );
    },
  );
  const writable = createMemo(() => shown(projects()) ?? []);
  const action = useAction(async (on: number, project: number, pid: number) => {
    const started = await startRemote(on, project, pid);
    navigate(`/app/debug/s/${started.id}`);
  });
  const submit = (event: SubmitEvent) => {
    const value = formValues(event);
    const on = machine();
    const pid = Number(value("pid"));
    if (on === null) {
      return;
    }
    if (!Number.isInteger(pid) || pid <= 0) {
      action.setError("Enter the id of the process to attach to.");
      return;
    }
    action.start(on.id, Number(value("project")), pid).catch(() => {});
  };
  return (
    <form class={styles.form} onSubmit={submit} aria-label="Start remote debug">
      <Show when={props.machines.length > 1}>
        <label class={styles.field}>
          <span>Machine</span>
          <select
            class={styles.input}
            onChange={(event) => setPicked(Number(event.currentTarget.value))}
          >
            <For each={props.machines}>
              {(each) => <option value={each.id}>{each.hostname}</option>}
            </For>
          </select>
        </label>
      </Show>
      <Show
        when={writable().length > 0}
        fallback={
          <Switch>
            <Match when={projects().kind === "error" && projects()}>
              {(failed) => (
                <p class={styles.muted} role="alert">
                  Could not load your projects:{" "}
                  {errorMessage((failed() as { error: unknown }).error)}
                </p>
              )}
            </Match>
            <Match when={projects().kind === "ready"}>
              <p class={styles.muted}>
                Starting a session needs write access to one of this machine's org's projects.
              </p>
            </Match>
          </Switch>
        }
      >
        <div class={styles.row}>
          <label class={styles.field}>
            <span>Project</span>
            <select name="project" class={styles.input}>
              <For each={writable()}>{(each) => <option value={each.id}>{each.name}</option>}</For>
            </select>
          </label>
          <label class={styles.field}>
            <span>Process id</span>
            <input
              name="pid"
              class={[styles.input, styles.pid]}
              inputmode="numeric"
              pattern="[0-9]+"
              required
              autocomplete="off"
            />
          </label>
          <Button type="submit" variant="primary" disabled={action.busy()}>
            {action.busy() ? "Attaching…" : "Start remote debug"}
          </Button>
        </div>
      </Show>
      <FormError error={action.error()} />
    </form>
  );
}
