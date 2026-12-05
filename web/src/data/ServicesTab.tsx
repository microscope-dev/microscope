import { createSignal, For, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { FormError } from "../auth/forms";
import { Section, Select } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
import {
  createRule,
  type DataProject,
  deleteRule,
  fetchServices,
  type Owner,
  RULE_KINDS,
  type RuleKind,
  type RoutingRule,
} from "./api";
import { Input, ReadOnly, useDataAction } from "./parts";
import { UnassignedInbox } from "./Unassigned";

import styles from "../orgs/orgs.module.css";

const KIND_LABEL: Record<RuleKind, string> = {
  process: "Process name",
  container: "Container name",
  image: "Container image",
  unit: "systemd unit",
};

const ANY = "";

function describe(rule: RoutingRule): string {
  if (rule.action === "exclude") {
    return "Never recorded";
  }
  const into = rule.projectName === null ? "the project the agent names" : rule.projectName;
  return rule.serviceName === null
    ? `Recorded into ${into}`
    : `Recorded into ${into} as ${rule.serviceName}`;
}

function RuleList(props: { rules: RoutingRule[]; owner: boolean; onChanged: () => Promise<void> }) {
  const remove = useDataAction(props.onChanged, async (id: number) => {
    await deleteRule(id);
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
                    aria-disabled={aria(remove.busy())}
                    onClick={() => void remove.start(rule.id)}
                  >
                    Delete
                  </Button>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <FormError error={remove.error()} />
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
      class={styles.inline}
      onSubmit={(event) => {
        event.preventDefault();
        void add.start();
      }}
    >
      <Input label="Pattern" value={pattern()} onInput={setPattern} required placeholder="api-*" />
      <Select
        label="Match on"
        value={kind()}
        options={RULE_KINDS.map((value) => ({ value, label: KIND_LABEL[value] }))}
        onChange={setKind}
      />
      <Select
        label="Then"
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
            { value: ANY, label: "Whatever the agent says" },
            ...targets().map((each) => ({ value: String(each.id), label: each.name })),
          ]}
          onChange={setProject}
        />
        <Input label="As service" value={service()} onInput={setService} placeholder="Optional" />
      </Show>
      <Button type="submit" variant="primary" aria-disabled={aria(add.busy())}>
        Add rule
      </Button>
      <FormError error={add.error()} />
    </form>
  );
}

/** Which programs agents record, into which projects, and the ones nobody has placed yet. */
export function ServicesTab(props: { owner: Owner }) {
  const load = useLoad(() => fetchServices(props.owner));
  return (
    <Loaded load={load} what="services">
      {(data) => (
        <>
          <Section title="Services">
            <Show
              when={data().services.length > 0}
              fallback={
                <EmptyState title="No services yet">
                  Services appear once an agent records a program into one of your projects.
                </EmptyState>
              }
            >
              <ul class={styles.list} aria-label="Services">
                <For each={data().services}>
                  {(each) => (
                    <li class={styles.row}>
                      <span class={styles.grow}>
                        <span>{each.name}</span>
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
            <RuleList rules={data().rules} owner={data().isOwner} onChanged={load.reload} />
            <Show
              when={data().isOwner}
              fallback={<ReadOnly>Only owners can change routing rules.</ReadOnly>}
            >
              <RuleForm owner={props.owner} projects={data().projects} onMade={load.reload} />
            </Show>
          </Section>
          <Show when={data().isOwner}>
            <Section title="Unassigned services">
              <UnassignedInbox
                owner={props.owner}
                programs={data().unassigned}
                projects={data().projects}
                onChanged={load.reload}
              />
            </Section>
          </Show>
        </>
      )}
    </Loaded>
  );
}
